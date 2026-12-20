//! "Import Fan Control…": pick a profile, see what maps, import. The conversion itself is
//! `hushcore::fancontrol`. First version by DejikoRU (issue #5).

use super::welcome::page;
use super::widgets::*;
use eframe::egui::{self, RichText, Ui};
use hushcore::config::{Config, MAX_PROFILE};
use hushcore::engine::{Cmd, Shared};
use hushcore::fancontrol::{merge, preview, read_json};
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OPENFILENAMEW};
use windows::core::{PWSTR, w};

/// Folder of a running Fan Control, if any.
fn running() -> Option<PathBuf> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, sysinfo::ProcessRefreshKind::nothing());
    let (pid, _) = sys.processes().iter().find(|(_, p)| p.name().eq_ignore_ascii_case("FanControl.exe"))?;
    let exe = hushcore::winutil::process_image_path(pid.as_u32()).unwrap_or_default();
    Some(exe.parent().unwrap_or(Path::new("")).to_owned())
}

/// Profiles of the running copy and the usual install folders, the last used one first.
fn candidates(running: Option<PathBuf>) -> Vec<String> {
    let mut roots: Vec<PathBuf> = running.into_iter().collect();
    for base in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA", "APPDATA"].iter().filter_map(std::env::var_os).map(PathBuf::from) {
        roots.extend(["FanControl", "Fan Control", "Programs/FanControl"].map(|d| base.join(d)));
    }
    let mut paths: Vec<String> = Vec::new();
    for dir in roots.into_iter().map(|p| p.join("Configurations")) {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let cache = read_json(&dir.join("CACHE")).ok();
        let last = cache.as_ref().and_then(|v| v["CurrentConfigFileName"].as_str()).and_then(|n| Path::new(n).file_name()?.to_str());
        let last = last.unwrap_or("userConfig.json");
        let is_json = |p: &PathBuf| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let mut files: Vec<PathBuf> = entries.flatten().take(512).map(|f| f.path()).filter(is_json).collect();
        files.sort_by_key(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            (!n.eq_ignore_ascii_case(last), n)
        });
        for f in files.iter().filter_map(|f| f.to_str()) {
            if !paths.iter().any(|p| p.eq_ignore_ascii_case(f)) {
                paths.push(f.to_owned());
            }
        }
    }
    paths
}

fn browse(hwnd: isize) -> Option<String> {
    let mut file = vec![0u16; 32768];
    let mut d = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: HWND(hwnd as *mut _),
        lpstrFilter: w!("Fan Control profile (*.json)\0*.json\0"),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: every buffer outlives this blocking call. The engine runs on its own thread.
    if !unsafe { GetOpenFileNameW(&mut d) }.as_bool() {
        return None;
    }
    String::from_utf16(&file[..file.iter().position(|&c| c == 0)?]).ok()
}

#[derive(Default)]
pub struct Importer {
    visible: bool,
    running: bool,
    choices: Vec<String>,
    selected: String,
    json: Option<serde_json::Value>,
    replace: bool,
    existing: String,
    name: String,
    activate: bool,
    error: String,
}

impl Importer {
    pub fn open(&mut self, cfg: &Config) {
        let running = running();
        let name = |i: u32| if i == 1 { "Fan Control".to_string() } else { format!("Fan Control {i}") };
        *self = Self {
            visible: true,
            running: running.is_some(),
            choices: candidates(running),
            name: (1..).map(name).find(|n| cfg.profile(n).is_none()).unwrap_or_default(),
            existing: cfg.base_profile.clone(),
            activate: true,
            ..Default::default()
        };
        self.selected = self.choices.first().cloned().unwrap_or_default();
        self.reload();
    }

    pub fn is_open(&self) -> bool {
        self.visible
    }

    fn reload(&mut self) {
        self.error.clear();
        self.json = None;
        if !self.selected.is_empty() {
            match read_json(Path::new(&self.selected)) {
                Ok(j) => self.json = Some(j),
                Err(e) => self.error = format!("Can't read this file: {e}"),
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui, sh: &Shared, hwnd: isize) {
        let cfg = sh.config.read().clone();
        let plan = self.json.as_ref().map(|j| preview(j, &sh.snapshot()));
        let (mut import, mut close) = (false, false);
        page(ui, "Import from Fan Control", "Your Fan Control file is only read, never changed.", |ui| {
            if self.running {
                note(ui, "Fan Control is running. Close it before you use the imported profile, or the two will fight over the fans.", AMBER());
            }
            card(ui, "Profile", |ui| {
                ui.horizontal(|ui| {
                    if self.choices.is_empty() {
                        note(ui, "No Fan Control profile found in the usual folders.", MUTED());
                    } else {
                        let w = (ui.available_width() - 110.0).max(200.0);
                        if dropdown(ui, "fc-path", &mut self.selected, &self.choices, w) {
                            self.reload();
                        }
                    }
                    if button(ui, "", "Browse…", Kind::Secondary, None, 30.0).clicked() {
                        if let Some(p) = browse(hwnd) {
                            if !self.choices.contains(&p) {
                                self.choices.push(p.clone());
                            }
                            self.selected = p;
                            self.reload();
                        }
                    }
                });
                match &plan {
                    Some(Err(e)) => note(ui, e, AMBER()),
                    Some(Ok(p)) => {
                        p.summary.iter().for_each(|t| note(ui, t, TEXT()));
                        p.skipped.iter().for_each(|t| note(ui, &format!("Skipped: {t}"), AMBER()));
                        if p.modes.is_empty() {
                            note(ui, "Nothing in this profile can be imported.", AMBER());
                        } else {
                            let hint = "Check that each fan and temperature is the right one. Ramp speed and hysteresis are approximate; response times aren't imported.";
                            note(ui, hint, DIM());
                        }
                    }
                    None => {}
                }
            });
            let count = plan.as_ref().and_then(|p| p.as_ref().ok()).map_or(0, |p| p.modes.len());
            if count > 0 {
                card(ui, "Import into", |ui| {
                    ui.horizontal(|ui| {
                        segmented(ui, "fc-dest", &mut self.replace, &[(false, "New profile"), (true, "Existing profile")], 280.0);
                        if self.replace {
                            let names: Vec<String> = cfg.profiles.iter().map(|p| p.name.clone()).filter(|n| !n.eq_ignore_ascii_case(MAX_PROFILE)).collect();
                            dropdown(ui, "fc-existing", &mut self.existing, &names, 220.0);
                        } else {
                            text_field(ui, &mut self.name, "Profile name", 220.0);
                        }
                    });
                    let rest = if self.replace { "Only the fans listed above change in that profile." } else { "In the new profile, fans that aren't listed above stay with the BIOS." };
                    note(ui, rest, DIM());
                    row(ui, "Switch to it now", "Pins this profile after the import", 44.0, |ui| {
                        toggle(ui, &mut self.activate);
                    });
                });
            }
            if !self.error.is_empty() {
                note(ui, &self.error, AMBER());
            }
            ui.horizontal(|ui| {
                if count > 0 {
                    let label = format!("{} {count} fan{}", if self.replace { "Replace" } else { "Import" }, if count == 1 { "" } else { "s" });
                    import = button(ui, "", &label, Kind::Primary, None, 34.0).clicked();
                }
                close = button(ui, "", "Cancel", Kind::Secondary, None, 34.0).clicked();
            });
        });
        if let Some(Ok(p)) = plan.filter(|_| import) {
            let name = if self.replace { &self.existing } else { &self.name }.trim().to_string();
            let mut done = Ok(());
            sh.edit_config(|c| done = merge(c, &p, &name, self.replace, self.activate));
            match done {
                Ok(()) => {
                    if self.activate {
                        sh.send(Cmd::SetProfile(Some(name)));
                    }
                    close = true;
                }
                Err(e) => self.error = e,
            }
        }
        if close {
            *self = Self::default();
            ui.ctx().request_repaint();
        }
    }
}

fn note(ui: &mut Ui, s: &str, color: egui::Color32) {
    ui.add(egui::Label::new(RichText::new(s).font(reg(12.5)).color(color)).wrap());
}
