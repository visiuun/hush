//! Any laptop whose fans are run by the ACPI embedded controller, driven with a NoteBook
//! FanControl model config (the JSON format of nbfc-linux, which carries every NBFC model).
//!
//! The config says which EC registers hold the fan speed and how to take and release
//! control; the EC itself is reached through PawnIO's `LpcACPIEC` module (ports 0x62 / 0x66
//! only) under the shared `Access_EC` mutex. Writing the wrong registers can confuse the EC,
//! so this backend only runs when the user put a config in place on purpose.

use super::lpc::BiosState;
use super::pawnio::{GlobalMutex, LPC_ACPI_EC, Module, MutexGuard};
use super::{ChipReading, SuperIo};
use serde::Deserialize;
use std::path::PathBuf;

const DATA: u64 = 0x62;
const CMD: u64 = 0x66;
const OBF: u8 = 0x01;
const IBF: u8 = 0x02;
const RD_EC: u8 = 0x80;
const WR_EC: u8 = 0x81;

/// `%ProgramData%\Hush\laptop.json`.
pub fn config_path() -> PathBuf {
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| ".".into());
    base.join("Hush").join("laptop.json")
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Config {
    #[serde(default)]
    hush_backend: Backend,
    #[serde(default)]
    notebook_model: String,
    #[serde(default)]
    read_write_words: bool,
    fan_configurations: Vec<FanConfig>,
    #[serde(default)]
    register_write_configurations: Vec<RegisterWrite>,
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
enum Backend {
    #[default]
    Ec,
    Ip3,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct FanConfig {
    read_register: u8,
    write_register: u8,
    min_speed_value: u16,
    max_speed_value: u16,
    #[serde(default)]
    independent_read_min_max_values: bool,
    #[serde(default)]
    min_speed_value_read: u16,
    #[serde(default)]
    max_speed_value_read: u16,
    #[serde(default)]
    reset_required: bool,
    #[serde(default)]
    fan_speed_reset_value: u16,
    #[serde(default)]
    fan_display_name: Option<String>,
    #[serde(default)]
    fan_speed_percentage_overrides: Vec<Override>,
    /// Hush extension (NBFC ignores it): where to read the fan's real RPM.
    #[serde(default)]
    hush_rpm: Option<RpmSource>,
}

/// `"HushRpm": { "Register": 149, "Divide": 491520 }` → RPM = 491520 / raw (a tach period), or
/// `"Multiply": 1.0` → RPM = raw × 1.0 (a tach count). `Register` defaults to the fan's
/// `ReadRegister`, `Words` to the config's `ReadWriteWords`. Only RPM words honor `BigEndian`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RpmSource {
    #[serde(default)]
    register: Option<u8>,
    #[serde(default)]
    words: Option<bool>,
    #[serde(default)]
    big_endian: bool,
    #[serde(default)]
    divide: Option<f32>,
    #[serde(default)]
    multiply: Option<f32>,
}

impl RpmSource {
    fn rpm(&self, raw: u16, words: bool) -> f32 {
        // Io::read_as always assembles the first byte into the low half.
        let raw = if words && self.big_endian { raw.swap_bytes() } else { raw };
        let all_ones = if words { 0xFFFF } else { 0xFF };
        match (self.divide, self.multiply) {
            // A stopped fan has no period: the EC reports 0 or all ones.
            (Some(d), _) => if raw == 0 || raw == all_ones { 0.0 } else { d / raw as f32 },
            (None, Some(m)) => raw as f32 * m,
            (None, None) => raw as f32,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Override {
    fan_speed_percentage: f32,
    fan_speed_value: u16,
    #[serde(default)]
    target_operation: Target,
}

#[derive(Deserialize, Default, PartialEq, Clone, Copy)]
enum Target {
    Read,
    Write,
    #[default]
    ReadWrite,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RegisterWrite {
    #[serde(default)]
    write_mode: WriteMode,
    #[serde(default)]
    write_occasion: Occasion,
    register: u8,
    value: u16,
    #[serde(default)]
    reset_required: bool,
    #[serde(default)]
    reset_value: u16,
    #[serde(default)]
    reset_write_mode: WriteMode,
}

#[derive(Deserialize, Default, Clone, Copy)]
enum WriteMode {
    #[default]
    Set,
    And,
    Or,
}

#[derive(Deserialize, Default, PartialEq, Clone, Copy)]
enum Occasion {
    #[default]
    OnInitialization,
    OnWriteFanSpeed,
}

struct Io {
    module: Module,
    mutex: GlobalMutex,
    words: bool,
}

impl WriteMode {
    /// What the register should hold, given what it holds now.
    fn result(self, now: u16, v: u16) -> u16 {
        match self {
            WriteMode::Set => v,
            WriteMode::And => now & v,
            WriteMode::Or => now | v,
        }
    }
}

impl Io {
    fn lock(&self) -> Result<MutexGuard<'_>, String> {
        self.mutex.lock(500).ok_or_else(|| "EC busy (another tool is holding it)".to_string())
    }

    fn status(&self) -> Result<u8, String> {
        self.module.call1("ioctl_pio_read", &[CMD]).map(|v| v as u8)
    }

    fn wait(&self, ready: impl Fn(u8) -> bool) -> Result<(), String> {
        for _ in 0..2000 {
            if ready(self.status()?) {
                return Ok(());
            }
        }
        Err("EC timeout".into())
    }

    fn out(&self, port: u64, v: u8) -> Result<(), String> {
        self.module.call0("ioctl_pio_write", &[port, v as u64])
    }

    fn read_byte(&self, reg: u8) -> Result<u8, String> {
        self.wait(|s| s & IBF == 0)?;
        self.out(CMD, RD_EC)?;
        self.wait(|s| s & IBF == 0)?;
        self.out(DATA, reg)?;
        self.wait(|s| s & OBF != 0)?;
        self.module.call1("ioctl_pio_read", &[DATA]).map(|v| v as u8)
    }

    fn write_byte(&self, reg: u8, v: u8) -> Result<(), String> {
        self.wait(|s| s & IBF == 0)?;
        self.out(CMD, WR_EC)?;
        self.wait(|s| s & IBF == 0)?;
        self.out(DATA, reg)?;
        self.wait(|s| s & IBF == 0)?;
        self.out(DATA, v)?;
        self.wait(|s| s & IBF == 0)
    }

    fn read(&self, reg: u8) -> Result<u16, String> {
        self.read_as(reg, self.words)
    }

    /// The OS's own EC driver can interleave with us: retry a couple of times.
    fn read_as(&self, reg: u8, words: bool) -> Result<u16, String> {
        let mut last = Err(String::new());
        for _ in 0..3 {
            last = (|| {
                let lo = self.read_byte(reg)? as u16;
                Ok(if words { lo | (self.read_byte(reg.wrapping_add(1))? as u16) << 8 } else { lo })
            })();
            if last.is_ok() {
                break;
            }
        }
        last
    }

    fn write(&self, reg: u8, v: u16) -> Result<(), String> {
        let mut last = Err(String::new());
        for _ in 0..3 {
            last = (|| {
                self.write_byte(reg, v as u8)?;
                if self.words { self.write_byte(reg.wrapping_add(1), (v >> 8) as u8) } else { Ok(()) }
            })();
            if last.is_ok() {
                break;
            }
        }
        last
    }

    fn write_mode(&self, reg: u8, v: u16, mode: WriteMode) -> Result<(), String> {
        let now = if matches!(mode, WriteMode::Set) { 0 } else { self.read(reg)? };
        self.write(reg, mode.result(now, v))
    }
}

pub struct Ec {
    io: Io,
    cfg: Config,
    manual: Vec<bool>,
    initialized: bool,
    /// The EC had cleared a manual mode bit at the last check (so it is logged once).
    dropped: std::cell::Cell<bool>,
    state: BiosState,
    mismatch: Option<String>,
    /// Per fan: the last accepted (duty, rpm) and how many ticks a jump has been held back.
    last: Vec<Option<(f32, f32)>>,
    held: Vec<u8>,
}

/// A tach that jumps by more than this in one tick is a glitch (low-speed EC readings can
/// briefly report 8000 RPM / 100 % on a fan that runs at 270).
const RPM_JUMP: f32 = 2500.0;
/// Ticks a glitch can be held back before it's believed after all.
const MAX_HELD: u8 = 2;

/// Holds the previous sample while a reading jumps implausibly, until it repeats.
pub(super) fn deglitch(last: &mut Option<(f32, f32)>, held: &mut u8, duty: f32, rpm: f32) -> (f32, f32) {
    match *last {
        Some((d, r)) if (rpm - r).abs() > RPM_JUMP && *held < MAX_HELD => {
            *held += 1;
            (d, r)
        }
        _ => {
            *held = 0;
            *last = Some((duty, rpm));
            (duty, rpm)
        }
    }
}

/// `Ok(None)` = no laptop config in place.
/// Checks that a config is one Hush can run; returns its model name.
pub fn validate(text: &str) -> Result<String, String> {
    parse(text).map(|c| c.notebook_model)
}

fn parse(text: &str) -> Result<Config, String> {
    let json: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if json["FanConfigurations"].as_array().is_some_and(|f| f.iter().any(|f| f.get("ReadRegister").is_none())) {
        return Err("this config drives the fans through ACPI methods, which Hush doesn't support".into());
    }
    let cfg: Config = serde_json::from_value(json).map_err(|e| e.to_string())?;
    if cfg.fan_configurations.is_empty() {
        return Err("no FanConfigurations".into());
    }
    if cfg.fan_configurations.iter().filter_map(|f| f.hush_rpm.as_ref()).any(|r| r.divide.is_some_and(|d| d <= 0.0)) {
        return Err("HushRpm: Divide must be positive".into());
    }
    Ok(cfg)
}

pub fn probe(driver: bool) -> Result<Option<Box<dyn SuperIo>>, String> {
    let path = config_path();
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(None) };
    let cfg = parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    // Select one controller before opening PawnIO or touching any EC registers.
    if cfg.hush_backend == Backend::Ip3 {
        return super::ip3::probe().map(Some);
    }
    if !driver {
        return Err("laptop EC config found, but the PawnIO driver is not installed".into());
    }
    let mutex = GlobalMutex::open(GlobalMutex::EC).ok_or("cannot open EC mutex")?;
    let io = Io { module: Module::load(LPC_ACPI_EC)?, mutex, words: cfg.read_write_words };
    let product = system_product();
    let (model, prod) = (cfg.notebook_model.to_ascii_lowercase(), product.to_ascii_lowercase());
    let mismatch = (!model.is_empty() && !prod.is_empty() && !prod.contains(&model) && !model.contains(&prod))
        .then(|| format!("config is for {}, this is {product}", cfg.notebook_model));
    let n = cfg.fan_configurations.len();
    let mut ec = Ec { io, cfg, manual: vec![false; n], initialized: false, dropped: Default::default(), state: BiosState::load("ec".into(), n), mismatch, last: vec![None; n], held: vec![0; n] };
    // Left in manual mode by a run that didn't exit cleanly.
    if (0..n).any(|i| ec.state.is_taken(i)) {
        let _ = ec.release_all();
    }
    {
        let _g = ec.io.lock()?;
        ec.io.read(ec.cfg.fan_configurations[0].read_register).map_err(|e| format!("EC not answering: {e}"))?;
    }
    Ok(Some(Box::new(ec)))
}

/// SMBIOS system product name ("ZenBook UX3402ZA", "HP Pavilion Laptop 15-eg0xxx", …).
pub fn system_product() -> String {
    winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .open_subkey(r"HARDWARE\DESCRIPTION\System\BIOS")
        .and_then(|k| k.get_value::<String, _>("SystemProductName"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

impl FanConfig {
    /// Read a shared speed/tach register once, even if only the tach uses both bytes.
    fn sample(&self, words: bool, read: impl Fn(u8, bool) -> Result<u16, String>) -> Result<(f32, Option<f32>), String> {
        let Some(src) = &self.hush_rpm else {
            return Ok((self.to_pct(read(self.read_register, words)?), None));
        };
        let reg = src.register.unwrap_or(self.read_register);
        let rpm_words = src.words.unwrap_or(words);
        let shared = reg == self.read_register;
        let speed = read(self.read_register, words || (shared && rpm_words))?;
        let raw = if shared { speed } else { read(reg, rpm_words)? };
        let duty = self.to_pct(if words { speed } else { speed & 0xff });
        Ok((duty, Some(src.rpm(if rpm_words { raw } else { raw & 0xff }, rpm_words))))
    }

    fn to_value(&self, pct: f32) -> u16 {
        if let Some(o) = self.fan_speed_percentage_overrides.iter().find(|o| o.target_operation != Target::Read && (o.fan_speed_percentage - pct).abs() < 0.5) {
            return o.fan_speed_value;
        }
        let (lo, hi) = (self.min_speed_value as f32, self.max_speed_value as f32);
        (lo + (hi - lo) * pct.clamp(0.0, 100.0) / 100.0).round() as u16
    }

    fn to_pct(&self, v: u16) -> f32 {
        if let Some(o) = self.fan_speed_percentage_overrides.iter().find(|o| o.target_operation != Target::Write && o.fan_speed_value == v) {
            return o.fan_speed_percentage;
        }
        let (lo, hi) = if self.independent_read_min_max_values {
            (self.min_speed_value_read, self.max_speed_value_read)
        } else {
            (self.min_speed_value, self.max_speed_value)
        };
        if lo == hi {
            return 0.0;
        }
        ((v as f32 - lo as f32) / (hi as f32 - lo as f32) * 100.0).clamp(0.0, 100.0)
    }
}

impl Ec {
    fn register_writes(&self, occasion: Occasion) -> Result<(), String> {
        for w in self.cfg.register_write_configurations.iter().filter(|w| w.write_occasion == occasion) {
            self.io.write_mode(w.register, w.value, w.write_mode)?;
        }
        Ok(())
    }

    /// Some firmware clears the manual mode bits of a single fan (Modern Standby does), and then
    /// ignores the speeds written for it. Sets the missing bits again. Only bit masks are
    /// checked: a plain value may legitimately read back as something else.
    fn keep_manual(&self) -> Result<(), String> {
        let mut dropped = Vec::new();
        for w in &self.cfg.register_write_configurations {
            if w.write_occasion != Occasion::OnInitialization || matches!(w.write_mode, WriteMode::Set) {
                continue;
            }
            let now = self.io.read(w.register)?;
            // Read twice: a garbled read must not be written back.
            if w.write_mode.result(now, w.value) != now && self.io.read(w.register)? == now {
                self.io.write(w.register, w.write_mode.result(now, w.value))?;
                dropped.push(format!("{:#04x} was {now:#04x}", w.register));
            }
        }
        if !dropped.is_empty() && !self.dropped.get() {
            crate::log(format!("the EC had dropped manual fan control ({}), set it again", dropped.join(", ")));
        }
        self.dropped.set(!dropped.is_empty());
        Ok(())
    }

    fn release(&mut self, i: usize) -> Result<(), String> {
        let f = &self.cfg.fan_configurations[i];
        if f.reset_required {
            let _g = self.io.lock()?;
            self.io.write(f.write_register, f.fan_speed_reset_value)?;
        }
        self.manual[i] = false;
        self.state.release(i);
        if !self.manual.iter().any(|&m| m) {
            self.reset_registers()?;
        }
        Ok(())
    }

    fn reset_registers(&mut self) -> Result<(), String> {
        let _g = self.io.lock()?;
        for w in self.cfg.register_write_configurations.iter().filter(|w| w.reset_required) {
            self.io.write_mode(w.register, w.reset_value, w.reset_write_mode)?;
        }
        self.initialized = false;
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), String> {
        let mut res = Ok(());
        for i in 0..self.manual.len() {
            self.manual[i] = true;
            if let Err(e) = self.release(i) {
                res = Err(e);
            }
        }
        res
    }
}

impl SuperIo for Ec {
    fn name(&self) -> String {
        let model = if self.cfg.notebook_model.is_empty() { "laptop".to_string() } else { self.cfg.notebook_model.clone() };
        match &self.mismatch {
            Some(m) => format!("EC · {model} (NBFC config; {m})"),
            None => format!("EC · {model} (NBFC config)"),
        }
    }

    fn fans(&self) -> usize {
        self.cfg.fan_configurations.len()
    }

    fn label(&self, i: usize) -> String {
        self.cfg.fan_configurations[i].fan_display_name.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("Fan {}", i + 1))
    }

    fn builtin(&self) -> bool {
        true
    }

    fn read(&mut self) -> Result<ChipReading, String> {
        let _g = self.io.lock()?;
        let mut r = ChipReading::default();
        for (i, f) in self.cfg.fan_configurations.iter().enumerate() {
            let (mut duty, mut rpm) = f.sample(self.io.words, |reg, words| self.io.read_as(reg, words))?;
            if let Some(v) = rpm {
                (duty, rpm) = {
                    let (d, v) = deglitch(&mut self.last[i], &mut self.held[i], duty, v);
                    (d, Some(v))
                };
            }
            r.rpm.push(rpm);
            r.duty.push(duty);
        }
        Ok(r)
    }

    fn apply(&mut self, i: usize, duty: Option<f32>) -> Result<(), String> {
        let Some(d) = duty else {
            return if self.manual[i] { self.release(i) } else { Ok(()) };
        };
        self.state.take(i, vec![1]);
        let _g = self.io.lock()?;
        if !self.initialized {
            self.register_writes(Occasion::OnInitialization)?;
            self.initialized = true;
        } else {
            self.keep_manual()?;
        }
        self.register_writes(Occasion::OnWriteFanSpeed)?;
        let f = &self.cfg.fan_configurations[i];
        self.io.write(f.write_register, f.to_value(d))?;
        self.manual[i] = true;
        Ok(())
    }

    fn is_manual(&self, i: usize) -> bool {
        self.manual[i]
    }

    /// The EC may have cleared its manual mode bits: the next write takes control again.
    fn resumed(&mut self) {
        self.initialized = false;
    }

    fn rearm(&mut self) -> bool {
        if let Err(e) = self.release_all() {
            crate::log(format!("handing the fans to the EC: {e}"));
        }
        true
    }

    fn restore_all(&mut self) {
        if self.manual.iter().any(|&m| m) || self.initialized {
            let _ = self.release_all();
        }
    }

    fn dump(&mut self) -> Result<String, String> {
        let _g = self.io.lock()?;
        let mut out = String::new();
        for (i, f) in self.cfg.fan_configurations.iter().enumerate() {
            out += &format!("fan{}: read[{:#04x}]={:?} write[{:#04x}]={:?}", i + 1, f.read_register, self.io.read(f.read_register), f.write_register, self.io.read(f.write_register));
            if let Some(src) = &f.hush_rpm {
                let (reg, words) = (src.register.unwrap_or(f.read_register), src.words.unwrap_or(self.io.words));
                if let Ok(raw) = self.io.read_as(reg, words) {
                    out += &format!(" rpm[{reg:#04x}]={raw} → {:.0}", src.rpm(raw, words));
                }
            }
            out += "\n";
        }
        Ok(out)
    }
}

impl Drop for Ec {
    fn drop(&mut self) {
        self.restore_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_hp_envy_config_reads_rpm() {
        let cfg = parse(include_str!("../../assets/laptops/HP ENVY x360 Convertible 15-eu0xxx.json")).unwrap();
        assert_eq!(cfg.fan_configurations.len(), 2);
        let f = &cfg.fan_configurations[0];
        let src = f.hush_rpm.as_ref().unwrap();
        // 0x52 is full speed: 5994 RPM, as HP's BIOS WMI reports it.
        assert_eq!(src.rpm(82, false).round(), 5994.0);
        assert_eq!(src.rpm(0, false), 0.0);
        assert_eq!(src.rpm(255, false), 0.0);
        assert!((f.to_pct(82) - 99.9).abs() < 0.01);
        assert_eq!(f.to_pct(255), 0.0);
    }

    #[test]
    fn dropped_manual_bits_are_noticed() {
        let cfg = parse(include_str!("../../assets/laptops/HP ENVY x360 Convertible 15-eu0xxx.json")).unwrap();
        let init: Vec<_> = cfg.register_write_configurations.iter().filter(|w| w.write_occasion == Occasion::OnInitialization).collect();
        assert_eq!(init.iter().map(|w| w.register).collect::<Vec<_>>(), [0x93, 0x81]);
        for w in init {
            assert_eq!(w.write_mode.result(0x05, w.value), 0x15);
            assert_eq!(w.write_mode.result(0x15, w.value), 0x15);
            assert_eq!(w.reset_write_mode.result(0x15, w.reset_value), 0x05);
        }
    }

    #[test]
    fn rpm_multiply() {
        let src: RpmSource = serde_json::from_str(r#"{"Multiply":2}"#).unwrap();
        assert_eq!(src.rpm(1200, true), 2400.0);
    }

    #[test]
    fn aubox_byte_control_and_word_tach() {
        let cfg = parse(include_str!("../../assets/laptops/CHUWI AuBox 8745HS.json")).unwrap();
        assert!(cfg.hush_backend == Backend::Ec);
        assert!(!cfg.read_write_words);
        assert_eq!(cfg.fan_configurations.len(), 1);
        let f = &cfg.fan_configurations[0];
        assert_eq!(f.write_register, 0x33);
        for pct in [0, 7, 25, 50, 75, 100] {
            assert_eq!(f.to_value(pct as f32), 128 + pct);
        }
        assert!(f.reset_required);
        assert_eq!(f.fan_speed_reset_value, 0xe5);
        let sample = |bytes| f.sample(false, |reg, words| {
            assert_eq!((reg, words), (0x35, true));
            Ok(u16::from_le_bytes(bytes))
        }).unwrap();
        assert_eq!(sample([0x10, 0x8f]), (100.0, Some(4239.0)));
        assert_eq!(sample([0x07, 0x01]), (43.75, Some(1793.0)));
        assert_eq!(sample([0, 0]), (0.0, Some(0.0)));
    }

    #[test]
    fn rpm_byte_order_only_affects_words_and_precedes_scaling() {
        let src: RpmSource = serde_json::from_str(r#"{"BigEndian":true,"Divide":1000}"#).unwrap();
        assert_eq!(src.rpm(0x0200, true), 500.0);
        assert_eq!(src.rpm(2, false), 500.0);
        assert_eq!(src.rpm(0xffff, true), 0.0);
    }

    #[test]
    fn rpm_can_override_width_without_repeating_read_register() {
        let mut cfg = parse(include_str!("../../assets/laptops/CHUWI AuBox 8745HS.json")).unwrap();
        let f = &mut cfg.fan_configurations[0];
        f.hush_rpm = Some(serde_json::from_str(r#"{"Words":true,"BigEndian":true}"#).unwrap());
        assert_eq!(f.sample(false, |_, words| {
            assert!(words);
            Ok(0x8f10)
        }).unwrap(), (100.0, Some(4239.0)));
        f.hush_rpm = Some(serde_json::from_str(r#"{"Words":false,"Multiply":256}"#).unwrap());
        assert_eq!(f.sample(true, |_, _| Ok(0x8f10)).unwrap().1, Some(4096.0));
    }

    #[test]
    fn glitches_are_held_back_but_real_changes_get_through() {
        let (mut last, mut held) = (None, 0u8);
        assert_eq!(deglitch(&mut last, &mut held, 5.0, 270.0), (5.0, 270.0));
        // 270 -> 8000 in one tick is a glitch: the old sample stays...
        assert_eq!(deglitch(&mut last, &mut held, 100.0, 8000.0), (5.0, 270.0));
        assert_eq!(deglitch(&mut last, &mut held, 5.0, 275.0), (5.0, 275.0));
        // ...but a jump that persists is believed after two ticks.
        assert_eq!(deglitch(&mut last, &mut held, 100.0, 4000.0), (5.0, 275.0));
        assert_eq!(deglitch(&mut last, &mut held, 100.0, 4000.0), (5.0, 275.0));
        assert_eq!(deglitch(&mut last, &mut held, 100.0, 4000.0), (100.0, 4000.0));
    }
}
