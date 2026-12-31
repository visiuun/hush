//! The control loop. Owns the hardware; everything else talks to it through `Shared`.
//!
//! Per fan, every tick:
//!   source temps → mix → EMA smoothing → hysteresis hold → slope look-ahead
//!   → curve → zero-RPM / floor → ramp limiting → start kick → write (only on change)
//! with global overrides for boost, critical temperature, lost sensors and calibration.

use crate::automation::Automation;
use crate::config::{Calibration, Config, Curve, FanMode, Mix};
use crate::hw::{self, Hub, nbfc};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Cmd {
    /// Pin a profile (None = back to automatic selection).
    SetProfile(Option<String>),
    /// Temporary per-fan override on top of the profile (None = clear).
    Override { fan: String, mode: Option<FanMode> },
    ClearOverrides,
    /// All fans to 100 % for N seconds (None = cancel).
    Boost(Option<f32>),
    /// Hand every fan back to the BIOS while paused.
    Pause(bool),
    Calibrate(Vec<String>),
    CancelCalibration,
    /// Search nbfc-linux for this laptop's config now, even if a search ran recently.
    NbfcSearch,
    /// Detect the hardware again (after a laptop config was added or removed).
    Rescan,
    Quit,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SensorView {
    pub id: String,
    pub name: String,
    pub group: String,
    pub value: f32,
    pub hidden: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FanView {
    pub id: String,
    pub name: String,
    pub rpm: Option<f32>,
    /// Duty the chip reports right now.
    pub duty: f32,
    /// Displayed target. A GPU stop request is Some(0) even when the driver implements it.
    /// None means there is no active target.
    pub target: Option<f32>,
    pub mode: String,
    /// Temperature the curve is currently looking at (after smoothing / look-ahead).
    pub source_temp: Option<f32>,
    pub overridden: bool,
    pub stalled: bool,
    pub hidden: bool,
    /// The board's own name for the header ("CHA_FAN1"), whatever the user calls it.
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub controllable: bool,
    /// The header that drives this one.
    #[serde(default)]
    pub linked: Option<String>,
    /// Lowest duty Hush sends, for pumps. `None` = an ordinary fan, which may stop.
    #[serde(default)]
    pub pump_floor: Option<f32>,
    #[serde(default)]
    /// Graphics card fans: the manual range. 0 % hands the fan back to the driver.
    pub gpu_limits: Option<[u32; 2]>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CalibStatus {
    pub fan: String,
    pub phase: String,
    pub progress: f32,
    pub queue: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub seq: u64,
    pub sensors: Vec<SensorView>,
    pub fans: Vec<FanView>,
    pub profile: String,
    pub profile_reason: String,
    pub pinned_profile: Option<String>,
    pub boost_left: Option<f32>,
    pub paused: bool,
    pub critical: bool,
    pub calibration: Option<CalibStatus>,
    pub chip: Option<String>,
    pub backends: Vec<(String, bool, String)>,
    pub cpu_load: Option<f32>,
    pub gpu_load: Option<f32>,
    pub gpu_power: Option<f32>,
    pub alerts: Vec<String>,
    pub tick_ms: f32,
    /// nbfc-linux config found for this laptop, ready to switch on.
    #[serde(default)]
    pub nbfc_found: Option<String>,
    /// That config ships with Hush and was tested on this model.
    #[serde(default)]
    pub nbfc_tested: bool,
    /// NVIDIA fans Hush could drive (count, lowest, highest duty), enabled or not.
    #[serde(default)]
    pub nv_layout: Option<[u32; 3]>,
    #[serde(default)]
    pub nv_key: String,
}

impl Snapshot {
    pub fn sensor(&self, id: &str) -> Option<&SensorView> {
        self.sensors.iter().find(|s| s.id == id)
    }
    pub fn fan(&self, id: &str) -> Option<&FanView> {
        self.fans.iter().find(|f| f.id == id)
    }
}

/// Rolling history for graphs. Series keys: `t:<sensor>`, `rpm:<fan>`, `duty:<fan>`.
#[derive(Default)]
pub struct History {
    pub t: VecDeque<f64>,
    pub series: HashMap<String, VecDeque<f32>>,
    pub cap: usize,
}

impl History {
    fn push(&mut self, t: f64, values: impl Iterator<Item = (String, f32)>) {
        self.t.push_back(t);
        let n = self.t.len();
        for (k, v) in values {
            let s = self.series.entry(k).or_default();
            // Series that appeared late are back-filled so indices line up with `t`.
            while s.len() + 1 < n {
                s.push_back(f32::NAN);
            }
            s.push_back(v);
        }
        for s in self.series.values_mut() {
            while s.len() < n {
                s.push_back(f32::NAN);
            }
        }
        while self.t.len() > self.cap.max(60) {
            self.t.pop_front();
            for s in self.series.values_mut() {
                s.pop_front();
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&VecDeque<f32>> {
        self.series.get(key)
    }
}

pub struct Shared {
    pub snap: RwLock<Arc<Snapshot>>,
    pub history: RwLock<History>,
    pub config: RwLock<Config>,
    /// Bump after editing `config` so the engine re-reads and persists it.
    pub config_rev: AtomicU64,
    pub tx: Mutex<Sender<Cmd>>,
    pub quit: AtomicBool,
    /// Set once every fan has been handed back to the BIOS on exit.
    pub stopped: AtomicBool,
    pub started: Instant,
    on_update: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Shared {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.lock().send(c);
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snap.read().clone()
    }

    pub fn edit_config(&self, f: impl FnOnce(&mut Config)) {
        f(&mut self.config.write());
        self.config_rev.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_on_update(&self, f: impl Fn() + Send + 'static) {
        *self.on_update.lock() = Some(Box::new(f));
    }
}

#[derive(Default)]
struct Ctl {
    ema: Option<f32>,
    slope: f32,
    held: f32,
    /// Last commanded duty (None = BIOS).
    out: Option<f32>,
    stopped: bool,
    kick_until: Option<Instant>,
    written: Option<Option<u8>>,
    written_at: Option<Instant>,
    lost_ticks: u32,
    stall_ticks: u32,
    /// This stall was reported, and how often (and when last) Hush tried to end it.
    stall_noted: bool,
    rearms: u32,
    rearmed_at: Option<Instant>,
    seen_spinning: bool,
    eff_temp: Option<f32>,
    /// The card is hot: its fans run at full speed until it cools down.
    gpu_hot: bool,
}

enum CalPhase {
    Max { until: Instant },
    Sweep { step: usize, until: Instant },
    Start { duty: f32, until: Instant },
}

const SWEEP: [f32; 15] = [90.0, 80.0, 70.0, 60.0, 50.0, 40.0, 35.0, 30.0, 25.0, 20.0, 15.0, 10.0, 6.0, 3.0, 0.0];

struct CalRun {
    fan: String,
    phase: CalPhase,
    samples: Vec<f32>,
    result: Calibration,
    /// Pumps are only measured down to here, never stopped.
    floor: Option<f32>,
}

/// `step` if the sweep goes that low.
fn sweep_step(step: usize, floor: Option<f32>) -> Option<usize> {
    SWEEP.get(step).filter(|&&d| d >= floor.unwrap_or(0.0)).map(|_| step)
}

pub struct Engine {
    sh: Arc<Shared>,
    rx: Receiver<Cmd>,
    hub: Hub,
    cfg: Config,
    cfg_rev: u64,
    dirty_since: Option<Instant>,
    ctl: HashMap<String, Ctl>,
    overrides: BTreeMap<String, FanMode>,
    pinned: Option<String>,
    boost_until: Option<Instant>,
    paused: bool,
    critical: bool,
    /// A GPU sensor is over the limit. Graphics card fans ignore a hot CPU: they can't cool it.
    critical_gpu: bool,
    cal_queue: VecDeque<String>,
    cal: Option<CalRun>,
    auto: Automation,
    sys: sysinfo::System,
    alerts: VecDeque<(Instant, String)>,
    seq: u64,
    nbfc: Option<nbfc::Lookup>,
    nbfc_job: Option<std::thread::JoinHandle<nbfc::Lookup>>,
    /// The automatic search ran (or wasn't needed) this session.
    nbfc_asked: bool,
    builtin: Vec<String>,
    /// Why GPU fan control stopped, so it is announced once.
    gpu_fault: Option<String>,
    chip_lost: bool,
    /// The laptop fans are with the firmware until then, to end a stall.
    retake_at: Option<Instant>,
}

impl Engine {
    pub fn start() -> Arc<Shared> {
        let (tx, rx) = channel();
        let cfg = Config::load();
        let sh = Arc::new(Shared {
            snap: RwLock::new(Arc::new(Snapshot::default())),
            history: RwLock::new(History { cap: cfg.settings.history_minutes as usize * 60, ..Default::default() }),
            config: RwLock::new(cfg.clone()),
            config_rev: AtomicU64::new(0),
            tx: Mutex::new(tx),
            quit: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            started: Instant::now(),
            on_update: Mutex::new(None),
        });
        let sh2 = sh.clone();
        std::thread::Builder::new()
            .name("hush-engine".into())
            .spawn(move || {
                let mut e = Engine {
                    sh: sh2,
                    rx,
                    hub: Hub::open(),
                    pinned: cfg.settings.pinned_profile.clone().filter(|p| cfg.profile(p).is_some()),
                    cfg,
                    cfg_rev: 0,
                    dirty_since: None,
                    ctl: HashMap::new(),
                    overrides: BTreeMap::new(),
                    // (`pinned`, above, comes back from the config: a hand-picked profile survives restarts.)
                    boost_until: None,
                    paused: false,
                    critical: false,
                    critical_gpu: false,
                    cal_queue: VecDeque::new(),
                    cal: None,
                    auto: Automation::default(),
                    sys: sysinfo::System::new(),
                    alerts: VecDeque::new(),
                    seq: 0,
                    nbfc: nbfc::cached(),
                    nbfc_job: None,
                    nbfc_asked: false,
                    builtin: Vec::new(),
                    gpu_fault: None,
                    chip_lost: false,
                    retake_at: None,
                };
                e.run();
            })
            .expect("engine thread");
        sh
    }

    fn run(&mut self) {
        let (mut sensors, mut fans, mut extra) = (Vec::new(), Vec::new(), hw::Extra::default());
        crate::winutil::watch_display();
        let mut last = Instant::now();
        let mut next = Instant::now();
        loop {
            // Commands are handled the moment they arrive; the tick keeps its own cadence.
            loop {
                let wait = next.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(wait) {
                    Ok(Cmd::Quit) => return self.shutdown(),
                    Ok(c) => {
                        self.handle(c);
                        // Re-evaluate right away so CLI/GUI changes feel instant.
                        next = Instant::now();
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return self.shutdown(),
                }
            }
            if self.sh.quit.load(Ordering::Acquire) {
                return self.shutdown();
            }
            let tick = Duration::from_millis(self.cfg.settings.tick_ms.clamp(250, 5000));
            next = Instant::now() + tick;
            let now = Instant::now();
            let dt = (now - last).as_secs_f32().clamp(0.05, 5.0);
            // In Modern Standby Hush can keep ticking, so the display coming back counts too.
            let woke = crate::winutil::display_woke();
            if slept(now - last) || woke {
                crate::log(if slept(now - last) {
                    format!("no tick for {} s (sleep?), setting the fans up again", (now - last).as_secs())
                } else {
                    "the display is back on (standby?), setting the fans up again".to_string()
                });
                self.hub.resumed();
                for c in self.ctl.values_mut() {
                    c.written = None;
                }
            }
            last = now;

            self.sync_config(now);
            self.hub.enable_ddr5(self.cfg.settings.ddr5_temps, self.cfg.settings.ddr5_poll_s);
            let nv = self.cfg.settings.nvfan_enabled(&self.hub.nv_key);
            self.hub.enable_nvfan(nv);
            self.hub.read(&mut sensors, &mut fans, &mut extra);
            let fault = self.hub.nv_fault();
            if fault.is_some() && fault != self.gpu_fault {
                self.alert(format!("GPU fans are back with the driver: {}", fault.as_deref().unwrap_or_default()));
            }
            self.gpu_fault = fault;
            // The motherboard controller stopped answering (fans drop out of the list meanwhile).
            let lost = match (&self.hub.backends.superio, self.hub.chip_name()) {
                (Err(e), Some(_)) => Some(e.clone()),
                _ => None,
            };
            if lost.is_some() != self.chip_lost {
                self.chip_lost = lost.is_some();
                let msg = match lost {
                    Some(e) => format!("Lost contact with the fan controller ({e}). The fans keep their last speed while Hush retries"),
                    None => "The fan controller is answering again".to_string(),
                };
                crate::log(&msg);
                self.alert(msg);
            }
            if !fans.iter().any(|f| f.gpu_limits.is_some()) {
                self.ctl.retain(|id, _| !id.starts_with("gpu.fan"));
                self.overrides.retain(|id, _| !id.starts_with("gpu.fan"));
            }
            self.adopt(&fans);
            self.auto.evaluate(&self.cfg, &sensors, self.pinned.as_deref());
            self.update_critical(&sensors);
            let views = self.control(&sensors, &fans, dt, now);
            self.platform_mode();
            self.step_nbfc(&fans);
            self.publish(&sensors, views, &extra, now);
        }
    }

    fn shutdown(&mut self) {
        self.hub.restore_all();
        if self.dirty_since.is_some() || self.sh.config_rev.load(Ordering::Acquire) != self.cfg_rev {
            let _ = self.sh.config.read().save();
        }
        self.sh.stopped.store(true, Ordering::Release);
    }

    fn alert(&mut self, msg: String) {
        if !self.alerts.iter().any(|(_, m)| *m == msg) {
            self.alerts.push_back((Instant::now(), msg));
        }
    }

    fn handle(&mut self, c: Cmd) {
        match c {
            Cmd::SetProfile(p) => {
                self.sync_config(Instant::now());
                self.pinned = p.and_then(|p| self.cfg.profile(&p).map(|p| p.name.clone()));
                let pinned = self.pinned.clone();
                self.edit_cfg(|c| c.settings.pinned_profile = pinned);
            }
            Cmd::Override { fan, mode: Some(m) } => {
                self.overrides.insert(fan, m);
            }
            Cmd::Override { fan, mode: None } => {
                self.overrides.remove(&fan);
            }
            Cmd::ClearOverrides => self.overrides.clear(),
            Cmd::Boost(s) => self.boost_until = s.map(|s| Instant::now() + Duration::from_secs_f32(s.clamp(1.0, 3600.0))),
            Cmd::Pause(p) => self.paused = p,
            Cmd::Calibrate(fans) => {
                for f in fans {
                    if !self.cal_queue.contains(&f) && self.cal.as_ref().is_none_or(|c| c.fan != f) {
                        self.cal_queue.push_back(f);
                    }
                }
            }
            Cmd::CancelCalibration => {
                self.cal_queue.clear();
                self.cal = None;
            }
            Cmd::NbfcSearch => {
                self.nbfc_asked = true;
                self.start_nbfc_search();
            }
            Cmd::Rescan => self.rescan(),
            Cmd::Quit => {}
        }
    }

    fn sync_config(&mut self, now: Instant) {
        let rev = self.sh.config_rev.load(Ordering::Acquire);
        if rev != self.cfg_rev {
            self.cfg_rev = rev;
            self.cfg = self.sh.config.read().clone();
            self.pinned = self.cfg.settings.pinned_profile.clone().filter(|p| self.cfg.profile(p).is_some());
            self.sh.history.write().cap = self.cfg.settings.history_minutes as usize * 60_000 / self.cfg.settings.tick_ms.max(250) as usize;
            self.dirty_since = Some(now);
        }
        self.hub.enable_storage(self.cfg.settings.drive_temps, self.cfg.settings.drive_poll_s);
        if self.dirty_since.is_some_and(|t| now - t > Duration::from_millis(800)) {
            self.dirty_since = None;
            if let Err(e) = self.cfg.save() {
                self.alert(format!("Could not save config: {e}"));
            }
        }
    }

    fn edit_cfg(&mut self, f: impl FnOnce(&mut Config)) {
        self.sh.edit_config(f);
        // Keep pins and the fan table in sync if adoption coincides with import.
        self.sync_config(Instant::now());
    }

    /// Registers fans the first time we see them (with spin-aware defaults).
    fn adopt(&mut self, fans: &[hw::Fan]) {
        let new: Vec<(String, bool, bool)> = fans
            .iter()
            .filter(|f| !self.cfg.fans.contains_key(&f.id))
            .map(|f| (f.id.clone(), f.builtin || f.rpm.unwrap_or(0.0) > 100.0, f.controllable))
            .collect();
        if !new.is_empty() {
            self.edit_cfg(|c| {
                for (id, spinning, controllable) in &new {
                    c.adopt_fan(id, *spinning, *controllable);
                }
            });
        }
    }

    /// Laptops without fan speed control look for an nbfc-linux config once (in the background,
    /// cached for a week); a match is offered in Settings → Hardware, never switched on by itself.
    fn step_nbfc(&mut self, fans: &[hw::Fan]) {
        self.builtin = fans.iter().filter(|f| f.builtin).map(|f| f.id.clone()).collect();
        if self.nbfc_job.as_ref().is_some_and(|j| j.is_finished()) {
            if let Some(l) = self.nbfc_job.take().and_then(|j| j.join().ok()) {
                if let Some(n) = l.usable() {
                    let kind = if l.tested { "a tested fan config" } else { "an NBFC fan config" };
                    self.alert(format!("Found {kind} for {n}: Settings → Hardware → Use it"));
                }
                self.nbfc = Some(l);
            }
        }
        // Give a laptop backend a few ticks to settle (ASUS finds out about curves on its first write).
        if self.nbfc_asked || self.seq < 5 {
            return;
        }
        self.nbfc_asked = true;
        let laptop = crate::winutil::has_battery() || !self.builtin.is_empty();
        let no_control = fans.iter().all(|f| !f.controllable || f.gpu_limits.is_some());
        if no_control && !hw::ec::config_path().exists() && nbfc::due(laptop) {
            self.start_nbfc_search();
        }
    }

    fn start_nbfc_search(&mut self) {
        if self.nbfc_job.is_none() {
            self.nbfc_job = std::thread::Builder::new().name("hush-nbfc".into()).spawn(nbfc::search).ok();
        }
    }

    /// Reopens the hardware. The fans that were part of the old laptop backend are forgotten,
    /// so the new backend's fans (which reuse their ids) get fresh defaults.
    fn rescan(&mut self) {
        self.hub.restore_all();
        self.hub = Hub::open();
        let gone = std::mem::take(&mut self.builtin);
        self.edit_cfg(|c| {
            for id in &gone {
                c.fans.remove(id);
                for p in &mut c.profiles {
                    p.fans.remove(id);
                }
            }
        });
        for id in &gone {
            self.overrides.remove(id);
        }
        self.ctl.clear();
        self.cal = None;
        self.cal_queue.clear();
    }

    /// Laptops without direct fan control: the firmware's own mode follows the profile.
    fn platform_mode(&mut self) {
        let mode = if self.paused {
            None
        } else if self.critical || self.boost_until.is_some() {
            Some(hw::PlatformMode::Full)
        } else {
            Some(hw::PlatformMode::for_profile(&self.auto.active))
        };
        for e in self.hub.set_mode(mode) {
            self.alert(e);
        }
    }

    fn update_critical(&mut self, sensors: &[hw::Sensor]) {
        let crit = self.cfg.settings.critical_temp;
        let max = |g: &str| sensors.iter().filter(|s| s.group == g).map(|s| s.value).fold(f32::MIN, f32::max);
        let gpu = max("GPU");
        let hot = max("CPU").max(gpu);
        self.critical_gpu = over_limit(self.critical_gpu, gpu, crit);
        if !self.critical && hot >= crit {
            self.critical = true;
            self.alert(format!("Critical temperature {hot:.0} °C — fans at 100 %"));
        }
        self.critical = over_limit(self.critical, hot, crit);
    }

    fn mode_for(&self, fan: &str) -> (FanMode, bool) {
        if let Some(m) = self.overrides.get(fan) {
            return (m.clone(), true);
        }
        let mode = self.cfg.profile(&self.auto.active).and_then(|p| p.fans.get(fan)).cloned().unwrap_or(FanMode::Bios);
        (mode, false)
    }

    fn source_temp(sensors: &[hw::Sensor], c: &Curve) -> Option<f32> {
        let vals: Vec<f32> = c.source.sensors.iter().filter_map(|id| sensors.iter().find(|s| &s.id == id)).map(|s| s.value).collect();
        if vals.is_empty() {
            return None;
        }
        Some(match c.source.mix {
            Mix::Max => vals.iter().cloned().fold(f32::MIN, f32::max),
            Mix::Avg => vals.iter().sum::<f32>() / vals.len() as f32,
        })
    }

    fn control(&mut self, sensors: &[hw::Sensor], fans: &[hw::Fan], dt: f32, now: Instant) -> Vec<FanView> {
        let boost = self.boost_until.is_some_and(|t| t > now);
        if !boost {
            self.boost_until = None;
        }
        self.step_calibration(fans, now);
        let calibrating = self.cal.as_ref().map(|c| c.fan.clone());

        let mut views = Vec::with_capacity(fans.len());
        let mut writes: Vec<(String, Option<f32>)> = Vec::new();
        let mut new_alerts = Vec::new();
        let mut gpu_stall = false;
        let mut rearm: Option<String> = None;
        let retaking = self.retake_at.is_some_and(|t| t > now);
        for f in fans {
            let info = self.cfg.fans.get(&f.id).cloned().unwrap_or_default();
            let calib = info.calibration.clone();
            let pump_floor = info.pump_floor(f.pump).filter(|_| f.controllable && f.gpu_limits.is_none());
            let (mode, overridden) = if f.controllable { self.mode_for(&f.id) } else { (FanMode::Bios, false) };
            let ctl = self.ctl.entry(f.id.clone()).or_default();
            let rpm = f.rpm.unwrap_or(0.0);
            if rpm > 100.0 {
                ctl.seen_spinning = true;
            }
            let mut mode_label = mode.label_for(f.gpu_limits.is_some()).to_string();

            // 1. What the profile / override wants (before global overrides).
            let mut missing_source = false;
            let wanted: Option<f32> = match &mode {
                FanMode::Bios => {
                    ctl.ema = None;
                    ctl.eff_temp = None;
                    None
                }
                FanMode::Fixed { duty } => {
                    ctl.ema = None;
                    ctl.eff_temp = None;
                    Some(match f.gpu_limits {
                        Some([lo,hi]) if *duty > 0.0 => (*duty).clamp(lo as f32, hi as f32),
                        _ => *duty
                    })
                }
                FanMode::Curve(c) => match Self::source_temp(sensors, c) {
                    Some(t) => {
                        ctl.lost_ticks = 0;
                        let tau = c.smoothing.max(0.0);
                        let a = if tau < 0.05 { 1.0 } else { 1.0 - (-dt / tau).exp() };
                        let prev = ctl.ema.unwrap_or(t);
                        let ema = prev + a * (t - prev);
                        if ctl.ema.is_none() {
                            ctl.held = ema;
                        }
                        let a2 = 1.0 - (-dt / 3.0f32).exp();
                        ctl.slope += a2 * ((ema - prev) / dt - ctl.slope);
                        ctl.ema = Some(ema);
                        ctl.held = ctl.held.clamp(ema, ema + c.hysteresis.max(0.0));
                        let eff = ctl.held + (ctl.slope.max(0.0) * c.lookahead).min(10.0);
                        ctl.eff_temp = Some(eff);
                        let mut d = c.eval(eff);
                        // Zero-RPM with its own hysteresis band.
                        if let Some([lo,hi]) = f.gpu_limits {
                            d = gpu_request(c, d, lo as f32, hi as f32);
                        } else if c.zero_rpm && pump_floor.is_none() {
                            if d < c.stop_below || (ctl.stopped && d < c.stop_below + 5.0) {
                                d = 0.0;
                            }
                        } else {
                            let floor = c.min_duty.max(calib.as_ref().map_or(0.0, |k| k.stop_duty + 3.0));
                            d = d.max(floor);
                        }
                        Some(d.clamp(0.0, 100.0))
                    }
                    None => {
                        missing_source = true;
                        ctl.lost_ticks += 1;
                        if ctl.lost_ticks == 3 && f.gpu_limits.is_none() {
                            new_alerts.push(format!("{}: curve sensors unavailable — failsafe {:.0} %", info.name_or(&f.default_name), self.cfg.settings.failsafe_duty));
                        }
                        Some(self.cfg.settings.failsafe_duty)
                    }
                },
            };

            // 2. Global overrides.
            let forced = if !f.controllable {
                mode_label = f.linked.as_ref().map_or("Read-only".into(), |l| format!("Linked to {l}"));
                None
            } else if calibrating.as_deref() == Some(&f.id) {
                mode_label = "Calibrating".into();
                self.cal.as_ref().map(|c| c.duty())
            } else if self.paused {
                mode_label = "Paused".into();
                None
            } else if (if f.gpu_limits.is_some() { self.critical_gpu } else { self.critical }) && !info.hidden {
                mode_label = "Critical".into();
                Some(100.0)
            } else if boost && !info.hidden {
                mode_label = "Boost".into();
                Some(100.0)
            } else {
                None
            };
            let instant = forced.is_some() && !self.paused;
            // Whatever asks for it (profile, override, calibration), a pump keeps running.
            let keep = |d: Option<f32>| d.map(|d| d.max(pump_floor.unwrap_or(0.0)));
            let target = if self.paused { None } else { keep(forced.or(wanted)) };

            // 3. Ramp limiting + start kick.
            let out = match target {
                None => None,
                // Full speed is a safety action (Max profile, 100 % fixed): never ramp into it.
                Some(t) if instant || t >= 99.5 => Some(t),
                Some(t) => {
                    let (up, down) = match &mode {
                        FanMode::Curve(c) => (c.ramp_up, c.ramp_down),
                        _ => (40.0, 20.0),
                    };
                    let cur = ctl.out.unwrap_or(f.duty);
                    let step = if t > cur { (up.max(0.5) * dt).min(t - cur) } else { -(down.max(0.5) * dt).min(cur - t) };
                    Some(cur + step)
                }
            };
            let out = keep(out);
            let mut cmd = out;
            if let Some(o) = out {
                let was_stopped = ctl.stopped || (ctl.out == Some(0.0));
                if o <= 0.0 {
                    ctl.stopped = true;
                } else {
                    if was_stopped && ctl.seen_spinning {
                        let kick = calib.as_ref().map_or(45.0, |k| (k.start_duty + 5.0).max(30.0));
                        if o < kick {
                            ctl.kick_until = Some(now + Duration::from_secs(2));
                        }
                    }
                    ctl.stopped = false;
                }
                if ctl.kick_until.is_some_and(|k| k > now) {
                    let kick = calib.as_ref().map_or(45.0, |k| (k.start_duty + 5.0).max(30.0));
                    cmd = Some(o.max(kick));
                }
            } else {
                ctl.stopped = false;
                ctl.kick_until = None;
            }
            ctl.out = out;
            // Keep the requested zero separate from the NVML release command.
            let mut released_target = None;
            if let Some([lo,hi]) = f.gpu_limits {
                let gpu_temp = sensors.iter().find(|s| s.id == "gpu").map(|s| s.value);
                ctl.gpu_hot = gpu_temp.is_some_and(|t| gpu_hot(ctl.gpu_hot, t));
                let auto = self.paused || info.hidden || gpu_temp.is_none() ||
                    (forced.is_none() && (missing_source || target.is_none_or(|v| v <= 0.0)));
                cmd = if auto {
                    if !self.paused {
                        let available = f.controllable && !info.hidden && gpu_temp.is_some() && !missing_source;
                        let (shown, state) = gpu_release_view(target, available, f.rpm, &mode_label);
                        released_target = shown;
                        mode_label = state.to_owned();
                    }
                    None
                } else if ctl.gpu_hot {
                    mode_label = "GPU hot".into();
                    Some(hi as f32)
                } else {
                    out.map(|v| v.round().clamp(lo as f32, hi as f32))
                };
                ctl.stopped = cmd.is_none();
                ctl.kick_until = None;
                ctl.out = match (cmd, out) {
                    (Some(_), Some(v)) if mode_label != "GPU hot" => Some(v.clamp(lo as f32, hi as f32)),
                    _ => cmd,
                };
            }

            // 4. Stall detection (only for fans known to have a tachometer).
            let expect_spin = if f.gpu_limits.is_some() {
                cmd.is_some() && f.manual
            } else {
                cmd.unwrap_or(f.duty) >= calib.as_ref().map_or(35.0, |k| k.stop_duty + 12.0)
            };
            if (ctl.seen_spinning || f.gpu_limits.is_some()) && expect_spin && rpm < 1.0 && ctl.kick_until.is_none_or(|k| k < now) {
                ctl.stall_ticks += 1;
            } else {
                ctl.stall_ticks = 0;
                ctl.stall_noted = false;
                if rpm >= 1.0 {
                    ctl.rearms = 0;
                }
            }
            let stalled = ctl.stall_ticks as f32 * dt > 8.0;
            if stalled && f.gpu_limits.is_some() && cmd.is_some() {
                cmd = None;
                mode_label = "Driver".into();
                gpu_stall = true;
                new_alerts.push(format!("{}: GPU fan stalled, requesting driver control", f.default_name));
            }
            if stalled && !ctl.stall_noted {
                ctl.stall_noted = true;
                let msg = format!("{} looks stalled (0 RPM at {:.0} %)", info.name_or(&f.default_name), cmd.unwrap_or(f.duty));
                crate::log(&msg);
                if self.cfg.settings.notify_stall {
                    new_alerts.push(msg);
                }
            }
            if stalled && f.builtin && cmd.is_some() && calibrating.is_none() && rearm.is_none() && may_rearm(ctl.rearms, ctl.rearmed_at.map(|t| now - t)) {
                ctl.rearms += 1;
                ctl.rearmed_at = Some(now);
                rearm = Some(f.id.clone());
            }

            // 5. Write only when the register value changes (or every 10 s to reassert).
            let raw = cmd.map(|d| (d.clamp(0.0, 100.0) * 2.55).round() as u8);
            let stale = ctl.written_at.is_none_or(|t| now - t > Duration::from_secs(10));
            if retaking && f.builtin {
                ctl.written = None;
            } else if f.controllable && (ctl.written != Some(raw) || (raw.is_some() && stale)) {
                writes.push((f.id.clone(), cmd));
                ctl.written = Some(raw);
                ctl.written_at = Some(now);
            }

            views.push(FanView {
                id: f.id.clone(),
                name: info.name_or(&f.default_name),
                rpm: f.rpm,
                duty: f.duty,
                target: cmd.or(released_target),
                mode: mode_label,
                source_temp: ctl.eff_temp,
                overridden,
                stalled,
                hidden: info.hidden,
                header: f.default_name.clone(),
                controllable: f.controllable,
                linked: f.linked.clone(),
                gpu_limits: f.gpu_limits,
                pump_floor,
            });
        }
        for a in new_alerts {
            self.alert(a);
        }
        if gpu_stall {
            self.hub.suspend_gpu();
            writes.retain(|(id,_)| !id.starts_with("gpu.fan"));
        }
        if let Some(id) = rearm.filter(|id| self.hub.rearm(id)) {
            let name = views.iter().find(|v| v.id == id).map_or(id.as_str(), |v| &v.name);
            crate::log(format!("{name}: handing the fans to the firmware for a moment, then taking control again"));
            self.retake_at = Some(now + Duration::from_secs(3));
            for f in fans.iter().filter(|f| f.builtin) {
                writes.retain(|(w, _)| *w != f.id);
                if let Some(c) = self.ctl.get_mut(&f.id) {
                    c.written = None;
                }
            }
        }
        for (id, e) in self.hub.set_many(&writes) {
            let name = views.iter().find(|v: &&FanView| v.id == id).map_or(id.as_str(), |v| &v.name);
            self.alert(format!("{name}: {e}"));
            if let Some(c) = self.ctl.get_mut(&id) {
                c.written = None;
            }
        }
        views
    }

    fn step_calibration(&mut self, fans: &[hw::Fan], now: Instant) {
        if self.cal.is_none() {
            if let Some(f) = self.cal_queue.pop_front() {
                let Some(x) = fans.iter().find(|x| x.id == f) else { return };
                let info = self.cfg.fans.get(&x.id).cloned().unwrap_or_default();
                let name = info.name_or(&x.default_name);
                if x.gpu_limits.is_some() { return; }
                if !x.controllable {
                    self.alert(format!("{name}: read-only, nothing to calibrate"));
                } else if x.builtin && x.rpm.is_none() {
                    self.alert(format!("{name}: no tachometer, nothing to calibrate"));
                } else {
                    self.cal = Some(CalRun {
                        fan: f,
                        phase: CalPhase::Max { until: now + Duration::from_secs(8) },
                        samples: Vec::new(),
                        result: Calibration::default(),
                        floor: info.pump_floor(x.pump),
                    });
                }
            }
        }
        let Some(run) = &mut self.cal else { return };
        let Some(rpm) = fans.iter().find(|f| f.id == run.fan).map(|f| f.rpm.unwrap_or(0.0)) else {
            self.cal = None;
            return;
        };
        run.samples.push(rpm);
        let settled = |s: &Vec<f32>| {
            let n = s.len().min(3);
            s[s.len() - n..].iter().sum::<f32>() / n.max(1) as f32
        };
        let step_s = Duration::from_secs(4);
        let mut done = false;
        match run.phase {
            CalPhase::Max { until } if now >= until => {
                run.result.max_rpm = settled(&run.samples);
                run.result.table.push([100.0, run.result.max_rpm]);
                run.samples.clear();
                if run.result.max_rpm < 100.0 {
                    done = true; // no tachometer / nothing connected
                } else if let Some(step) = sweep_step(0, run.floor) {
                    run.phase = CalPhase::Sweep { step, until: now + step_s };
                } else {
                    done = true;
                }
            }
            CalPhase::Sweep { step, until } if now >= until => {
                let r = settled(&run.samples);
                run.samples.clear();
                run.result.table.push([SWEEP[step], r]);
                let next = sweep_step(step + 1, run.floor);
                if r < 50.0 || next.is_none() {
                    run.result.stop_duty = if r < 50.0 { SWEEP[step.saturating_sub(1)].min(SWEEP[step] + 3.0) } else { 0.0 };
                    if r < 50.0 && run.floor.is_none() {
                        run.phase = CalPhase::Start { duty: SWEEP[step], until: now + step_s };
                    } else {
                        run.result.start_duty = 0.0;
                        done = true;
                    }
                } else if let Some(step) = next {
                    run.phase = CalPhase::Sweep { step, until: now + step_s };
                }
            }
            CalPhase::Start { duty, until } if now >= until => {
                let r = settled(&run.samples);
                run.samples.clear();
                if r > 50.0 || duty >= 100.0 {
                    run.result.start_duty = duty;
                    done = true;
                } else {
                    run.phase = CalPhase::Start { duty: (duty + 4.0).min(100.0), until: now + step_s };
                }
            }
            _ => {}
        }
        if done {
            let run = self.cal.take().unwrap();
            let id = run.fan.clone();
            let has_fan = run.result.max_rpm >= 100.0;
            let pump = run.floor.is_some();
            let fan = fans.iter().find(|f| f.id == id);
            // Laptop fans and pumps are real even when they report no speed.
            let builtin = pump || fan.is_some_and(|f| f.builtin);
            let header = fan.map_or(id.as_str(), |f| &f.default_name);
            let name = self.cfg.fans.get(&id).map(|f| f.name_or(header)).unwrap_or(header.into());
            self.edit_cfg(|c| {
                let e = c.fans.entry(id.clone()).or_default();
                e.calibration = has_fan.then_some(run.result.clone());
                if !has_fan && !builtin {
                    e.hidden = true;
                }
            });
            if let Some(c) = self.ctl.get_mut(&id) {
                c.written = None;
                c.out = None;
            }
            self.alert(if has_fan && pump {
                let low = run.result.table.last().copied().unwrap_or_default();
                format!("{name} measured: max {:.0} RPM · {:.0} RPM at {:.0} %", run.result.max_rpm, low[1], low[0])
            } else if has_fan {
                format!(
                    "{name} calibrated: max {:.0} RPM · stops below {:.0} % · starts at {:.0} %",
                    run.result.max_rpm, run.result.stop_duty, run.result.start_duty
                )
            } else if builtin {
                format!("{name}: no RPM reading, calibration skipped")
            } else {
                format!("{name}: no fan detected on this header (hidden)")
            });
        }
    }

    fn publish(&mut self, sensors: &[hw::Sensor], fans: Vec<FanView>, extra: &hw::Extra, now: Instant) {
        self.seq += 1;
        self.sys.refresh_cpu_usage();
        let cpu_load = self.sys.global_cpu_usage();
        while self.alerts.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(20)) {
            self.alerts.pop_front();
        }
        let b = &self.hub.backends;
        let backend = |n: &str, r: &Result<String, String>| match r {
            Ok(s) => (n.to_string(), true, s.clone()),
            Err(e) => (n.to_string(), false, e.clone()),
        };
        let mut backends = vec![backend("Fans", &b.superio), backend("CPU", &b.cpu), backend("GPU", &b.gpu)];
        if self.nbfc_job.is_some() {
            backends.push(("NBFC".into(), true, format!("searching nbfc-linux for {}…", hw::ec::system_product())));
        } else if let Some(l) = &self.nbfc {
            backends.push(backend("NBFC", &nbfc::describe(l)));
        }
        backends.extend(self.hub.extra_backends());
        let nbfc_found = self.nbfc.as_ref().filter(|_| !hw::ec::config_path().exists()).and_then(|l| l.usable().map(String::from));
        let nbfc_tested = nbfc_found.is_some() && self.nbfc.as_ref().is_some_and(|l| l.tested);
        let sensors_v: Vec<SensorView> = sensors
            .iter()
            .map(|s| SensorView {
                id: s.id.clone(),
                name: self.cfg.sensor_name(&s.id, &s.name),
                group: s.group.clone(),
                value: s.value,
                hidden: self.cfg.hidden_sensors.contains(&s.id),
            })
            .collect();
        let t = (now - self.sh.started).as_secs_f64();
        {
            let mut h = self.sh.history.write();
            let vals = sensors_v
                .iter()
                .map(|s| (format!("t:{}", s.id), s.value))
                .chain(fans.iter().flat_map(|f| [(format!("rpm:{}", f.id), f.rpm.unwrap_or(f32::NAN)), (format!("duty:{}", f.id), f.duty)]));
            h.push(t, vals);
        }
        let cal = self.cal.as_ref().map(|c| CalibStatus {
            fan: c.fan.clone(),
            phase: match c.phase {
                CalPhase::Max { .. } => "Measuring max speed".into(),
                CalPhase::Sweep { step, .. } => format!("Sweeping down · {:.0} %", SWEEP[step]),
                CalPhase::Start { duty, .. } => format!("Finding start duty · {duty:.0} %"),
            },
            progress: match c.phase {
                CalPhase::Max { .. } => 0.05,
                CalPhase::Sweep { step, .. } => 0.1 + 0.6 * step as f32 / SWEEP.len() as f32,
                CalPhase::Start { duty, .. } => 0.7 + 0.3 * (duty / 60.0).min(1.0),
            },
            queue: self.cal_queue.len(),
        });
        let snap = Snapshot {
            seq: self.seq,
            sensors: sensors_v,
            fans,
            profile: self.auto.active.clone(),
            profile_reason: self.auto.reason.clone(),
            pinned_profile: self.pinned.clone(),
            boost_left: self.boost_until.map(|t| t.saturating_duration_since(now).as_secs_f32()),
            paused: self.paused,
            critical: self.critical,
            calibration: cal,
            chip: self.hub.chip_name(),
            backends,
            cpu_load: Some(cpu_load),
            gpu_load: extra.gpu_util,
            gpu_power: extra.gpu_power_w,
            alerts: self.alerts.iter().map(|(_, m)| m.clone()).collect(),
            tick_ms: self.cfg.settings.tick_ms as f32,
            nbfc_found,
            nbfc_tested,
            nv_layout: self.hub.nv_layout,
            nv_key: self.hub.nv_key.clone(),
        };
        *self.sh.snap.write() = Arc::new(snap);
        if let Some(f) = &*self.sh.on_update.lock() {
            f();
        }
    }
}

impl CalRun {
    fn duty(&self) -> f32 {
        match self.phase {
            CalPhase::Max { .. } => 100.0,
            CalPhase::Sweep { step, .. } => SWEEP[step],
            CalPhase::Start { duty, .. } => duty,
        }
    }
}

impl crate::config::FanInfo {
    pub fn name_or(&self, default: &str) -> String {
        if self.name.trim().is_empty() { default.to_string() } else { self.name.trim().to_string() }
    }
}

/// Ticks are at most 5 s apart, so a longer gap means the PC (or just Hush) was suspended.
/// Setting the fans up again is harmless if it wasn't.
fn slept(gap: Duration) -> bool {
    gap > Duration::from_secs(15)
}

/// A stalled laptop fan gets three tries, a minute apart. After that it is probably blocked
/// or broken, and interrupting the other fan again won't help.
fn may_rearm(tries: u32, since_last: Option<Duration>) -> bool {
    tries < 3 && since_last.is_none_or(|t| t > Duration::from_secs(60))
}

/// Critical from `limit` on, until it drops more than 5 °C below.
fn over_limit(was: bool, t: f32, limit: f32) -> bool {
    t >= if was { limit - 5.0 } else { limit }
}

/// A quiet curve must not cook the card: full speed from 85 °C until it is back under 80 °C.
fn gpu_hot(was: bool, t: f32) -> bool {
    t >= if was { 80.0 } else { 85.0 }
}

fn gpu_request(c: &Curve, requested: f32, lo: f32, hi: f32) -> f32 {
    // At the exact threshold resume manual control. Temperature hysteresis
    // remains in the engine, but the case-fan +5% restart rule does not apply.
    if c.zero_rpm && requested < c.stop_below.clamp(lo, hi) { 0.0 }
    else { requested.max(c.min_duty).clamp(lo, hi) }
}

// Zero RPM describes a measured stop. While coasting down, keep the actual mode.
fn gpu_release_view(target: Option<f32>, available: bool, rpm: Option<f32>, mode: &str) -> (Option<f32>, &str) {
    if available && target == Some(0.0) {
        (Some(0.0), if rpm == Some(0.0) { "Zero RPM" } else { mode })
    } else {
        (None, "Driver")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_ticks_are_not_sleep() {
        assert!(!slept(Duration::from_secs(5)) && !slept(Duration::from_secs(15)));
        assert!(slept(Duration::from_secs(16)));
    }

    /// An EC whose second fan ignores its speed from `break_at` on, until control was handed
    /// back and taken again (never, if `dead`).
    struct FakeEc {
        duty: [Option<f32>; 2],
        broken: bool,
        dead: bool,
        rearms: Arc<AtomicU64>,
    }

    impl hw::SuperIo for FakeEc {
        fn name(&self) -> String {
            "fake".into()
        }
        fn fans(&self) -> usize {
            2
        }
        fn builtin(&self) -> bool {
            true
        }
        fn read(&mut self) -> Result<hw::ChipReading, String> {
            let duty: Vec<f32> = (0..2).map(|i| if i == 1 && self.broken { 0.0 } else { self.duty[i].unwrap_or(0.0) }).collect();
            Ok(hw::ChipReading { rpm: duty.iter().map(|d| Some(d * 50.0)).collect(), duty, ..Default::default() })
        }
        fn apply(&mut self, i: usize, duty: Option<f32>) -> Result<(), String> {
            // 12.0 is the test's cue for the firmware dropping fan 2.
            self.broken |= duty == Some(12.0);
            self.duty[i] = duty;
            Ok(())
        }
        fn is_manual(&self, i: usize) -> bool {
            self.duty[i].is_some()
        }
        fn rearm(&mut self) -> bool {
            self.rearms.fetch_add(1, Ordering::Relaxed);
            self.duty = [None; 2];
            self.broken = self.dead;
            true
        }
        fn restore_all(&mut self) {}
        fn dump(&mut self) -> Result<String, String> {
            Ok(String::new())
        }
    }

    /// Runs the control loop on simulated time; returns the last (duty, rpm) of both fans,
    /// the hand-overs, and for how many ticks fan 1 was without control.
    fn stall_run(dead: bool, seconds: u64) -> (Vec<(f32, f32)>, u64, u32) {
        let rearms = Arc::new(AtomicU64::new(0));
        let (tx, rx) = channel();
        let cfg = Config::default();
        let sh = Arc::new(Shared {
            snap: RwLock::new(Arc::new(Snapshot::default())),
            history: RwLock::new(History::default()),
            config: RwLock::new(cfg.clone()),
            config_rev: AtomicU64::new(0),
            tx: Mutex::new(tx),
            quit: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            started: Instant::now(),
            on_update: Mutex::new(None),
        });
        let mut e = Engine {
            sh,
            rx,
            hub: Hub::simulated(Box::new(FakeEc { duty: [None; 2], broken: false, dead, rearms: rearms.clone() })),
            cfg,
            cfg_rev: 0,
            dirty_since: None,
            ctl: HashMap::new(),
            overrides: ["fan1", "fan2"].map(|f| (f.to_string(), FanMode::Fixed { duty: 60.0 })).into(),
            pinned: None,
            boost_until: None,
            paused: false,
            critical: false,
            critical_gpu: false,
            cal_queue: VecDeque::new(),
            cal: None,
            auto: Automation::default(),
            sys: sysinfo::System::new(),
            alerts: VecDeque::new(),
            seq: 0,
            nbfc: None,
            nbfc_job: None,
            nbfc_asked: true,
            builtin: Vec::new(),
            gpu_fault: None,
            chip_lost: false,
            retake_at: None,
        };
        let (mut sensors, mut fans, mut extra) = (Vec::new(), Vec::new(), hw::Extra::default());
        let start = Instant::now();
        let mut without = 0;
        for s in 0..seconds {
            if s == 10 {
                e.hub.set_many(&[("fan2".into(), Some(12.0))]);
            }
            e.hub.read(&mut sensors, &mut fans, &mut extra);
            without += (s > 0 && !fans[0].manual) as u32;
            e.control(&sensors, &fans, 1.0, start + Duration::from_secs(s));
        }
        e.hub.read(&mut sensors, &mut fans, &mut extra);
        let stats = fans.iter().map(|f| (f.duty, f.rpm.unwrap())).collect();
        (stats, rearms.load(Ordering::Relaxed), without)
    }

    #[test]
    fn a_stalled_laptop_fan_is_taken_over_again() {
        let (fans, rearms, without) = stall_run(false, 40);
        assert_eq!(fans, [(60.0, 3000.0); 2]);
        assert_eq!(rearms, 1);
        assert!((2..=4).contains(&without), "{without}");
    }

    #[test]
    fn a_dead_laptop_fan_is_given_up_on() {
        let (fans, rearms, without) = stall_run(true, 600);
        assert_eq!(fans, [(60.0, 3000.0), (0.0, 0.0)]);
        assert_eq!(rearms, 3);
        assert!(without <= 12, "{without}");
    }

    #[test]
    fn stalled_fans_get_a_few_spaced_tries() {
        assert!(may_rearm(0, None));
        assert!(!may_rearm(1, Some(Duration::from_secs(30))) && may_rearm(1, Some(Duration::from_secs(61))));
        assert!(!may_rearm(3, Some(Duration::from_secs(600))));
    }

    #[test]
    fn gpu_hot_has_a_hold_band() {
        assert!(!over_limit(false, 89.9, 90.0) && over_limit(false, 90.0, 90.0));
        assert!(over_limit(true, 85.0, 90.0) && !over_limit(true, 84.9, 90.0));
        assert!(!gpu_hot(false, 84.0) && gpu_hot(false, 85.0));
        assert!(gpu_hot(true, 80.0) && !gpu_hot(true, 79.0));
    }
    #[test]
    fn nvfan_zero_threshold_follows_hardware_and_resumes_at_limit(){
        let mut c=Curve{zero_rpm:true,stop_below:6.,min_duty:0.,..Default::default()};
        for lo in [20.,30.,36.] {
            assert_eq!(gpu_request(&c,lo-0.01,lo,100.),0.);
            assert_eq!(gpu_request(&c,lo,lo,100.),lo);
        }
        c.stop_below=40.;
        assert_eq!(gpu_request(&c,39.,30.,100.),0.);
        assert_eq!(gpu_request(&c,40.,30.,100.),40.);
        c.zero_rpm=false;
        assert_eq!(gpu_request(&c,0.,30.,100.),30.);
    }
    #[test]
    fn nvfan_zero_is_a_target_not_an_rpm_measurement() {
        for mode in ["Curve", "Fixed"] {
            assert_eq!(gpu_release_view(Some(0.),true,Some(0.),mode), (Some(0.),"Zero RPM"));
            assert_eq!(gpu_release_view(Some(0.),true,Some(410.),mode), (Some(0.),mode));
            assert_eq!(gpu_release_view(Some(0.),true,None,mode), (Some(0.),mode));
            assert_eq!(gpu_release_view(Some(0.),false,Some(0.),mode), (None,"Driver"));
        }
        assert_eq!(gpu_release_view(None,true,Some(0.),"BIOS"), (None,"Driver"));
        assert_eq!(gpu_release_view(Some(50.),false,None,"Fixed"), (None,"Driver"));
    }

    #[test]
    fn pump_calibration_never_goes_below_the_minimum() {
        let sweep = |floor| (0..).map_while(|i| sweep_step(i, floor)).map(|i| SWEEP[i]).collect::<Vec<_>>();
        assert_eq!(sweep(None), SWEEP);
        assert_eq!(sweep(Some(40.0)), [90.0, 80.0, 70.0, 60.0, 50.0, 40.0]);
        assert_eq!(sweep(Some(45.0)), [90.0, 80.0, 70.0, 60.0, 50.0]);
        assert!(sweep(Some(95.0)).is_empty());
    }
}
