//! Optional control of the one NVML adapter paired with Hush's "gpu" sensor.
//! Uses the NVML instance kept alive by gpu.rs. No writes during discovery.
//! A channel is released only if Hush claimed it: this session, or one that was killed before it
//! could hand the fan back (the claim is on disk, like the motherboard headers).
//! NVML control written by DejikoRU (issue #4).
use super::Fan;
use super::lpc::BiosState;
use std::ffi::c_void;
use std::time::{Duration, Instant};

type Dev = *mut c_void;
type Result<T> = std::result::Result<T, String>;
type Query = unsafe extern "C" fn(Dev, u32, *mut u32) -> i32;

#[repr(C)]
struct Rpm {
    version: u32,
    fan: u32,
    speed: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
}

fn check(code: i32, op: &str) -> Result<()> {
    match code {
        0 => Ok(()),
        4 => Err(format!("{op}: NVML permission denied (4), elevation required")),
        _ => Err(format!("{op}: NVML error {code}")),
    }
}

struct Api {
    dev: Dev,
    speed: Query,
    policy: Query,
    target: Query,
    rpm: unsafe extern "C" fn(Dev, *mut Rpm) -> i32,
    set: unsafe extern "C" fn(Dev, u32, u32) -> i32,
    reset: unsafe extern "C" fn(Dev, u32) -> i32,
}

pub(super) struct Fans {
    api: Api,
    limits: [u32; 2],
    owned: Vec<Option<u32>>,
    verified: Vec<bool>,
    /// Claims that survive a crash. `None` in tests.
    claims: Option<BiosState>,
    /// When the driver or another program last changed a fan Hush was driving.
    lost: Option<Instant>,
}

impl Fans {
    pub fn open() -> Result<Self> {
        let name: Vec<u16> = "nvml.dll".encode_utf16().chain([0]).collect();
        // SAFETY: gpu::Gpu::open_all retains the initialized NVML library for process
        // lifetime. Only resolve documented NVML symbols with their exact C ABI.
        let module = unsafe { GetModuleHandleW(name.as_ptr()) };
        if module.is_null() {
            return Err("NVML is not loaded".into());
        }
        macro_rules! sym {
            ($name:literal, $typ:ty) => {{
                let p = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) };
                if p.is_null() {
                    return Err(format!("Missing {}", $name));
                }
                unsafe { std::mem::transmute::<*mut c_void, $typ>(p) }
            }};
        }
        let count = sym!("nvmlDeviceGetCount_v2", unsafe extern "C" fn(*mut u32) -> i32);
        let handle = sym!("nvmlDeviceGetHandleByIndex_v2", unsafe extern "C" fn(u32, *mut Dev) -> i32);
        let fans = sym!("nvmlDeviceGetNumFans", unsafe extern "C" fn(Dev, *mut u32) -> i32);
        let range = sym!("nvmlDeviceGetMinMaxFanSpeed", unsafe extern "C" fn(Dev, *mut u32, *mut u32) -> i32);
        let (mut n, mut dev, mut lo, mut hi) = (0, std::ptr::null_mut(), 0, 0);
        unsafe {
            check(count(&mut n), "GPU count")?;
            if n != 1 {
                return Err("Requires exactly one NVIDIA GPU".into());
            }
            check(handle(0, &mut dev), "GPU handle")?;
            check(fans(dev, &mut n), "Fan count")?;
            check(range(dev, &mut lo, &mut hi), "Fan limits")?;
        }
        if !(1..=16).contains(&n) || lo == 0 || lo >= hi || hi != 100 {
            return Err(format!("Unsupported fan layout ({n} fans, {lo}–{hi}%)"));
        }
        let api = Api {
            dev,
            speed: sym!("nvmlDeviceGetFanSpeed_v2", Query),
            policy: sym!("nvmlDeviceGetFanControlPolicy_v2", Query),
            target: sym!("nvmlDeviceGetTargetFanSpeed", Query),
            rpm: sym!("nvmlDeviceGetFanSpeedRPM", unsafe extern "C" fn(Dev, *mut Rpm) -> i32),
            set: sym!("nvmlDeviceSetFanSpeed_v2", unsafe extern "C" fn(Dev, u32, u32) -> i32),
            reset: sym!("nvmlDeviceSetDefaultFanSpeed_v2", unsafe extern "C" fn(Dev, u32) -> i32),
        };
        let n = n as usize;
        let claims = Some(BiosState::load("nvml".into(), n));
        let mut me = Self { api, limits: [lo, hi], owned: vec![None; n], verified: vec![false; n], claims, lost: None };
        for i in 0..n {
            if me.claims.as_ref().is_some_and(|c| c.is_taken(i)) {
                match me.reset(i) {
                    Ok(()) => crate::log(format!("GPU fan {} was left in manual mode, handed back to the driver", i + 1)),
                    Err(e) => crate::log(format!("GPU fan {}: could not hand it back to the driver: {e}", i + 1)),
                }
            }
        }
        Ok(me)
    }

    pub(super) fn layout(&self) -> [u32; 3] {
        [self.owned.len() as u32, self.limits[0], self.limits[1]]
    }

    fn query(&self, func: Query, i: usize, op: &str) -> Result<u32> {
        let mut v = 0;
        check(unsafe { func(self.api.dev, i as u32, &mut v) }, op)?;
        Ok(v)
    }

    fn policy(&self, i: usize) -> Result<u32> {
        self.query(self.api.policy, i, "Fan policy")
    }

    pub fn read(&mut self) -> Result<Vec<Fan>> {
        let mut out = Vec::new();
        let mut lost = false;
        for i in 0..self.owned.len() {
            let own = self.owned[i];
            let policy = self.policy(i)?;
            let target = self.query(self.api.target, i, "Fan target")?;
            if !matches_owner(own, policy, target) {
                if own.is_none() {
                    return Err(format!(
                        "GPU fan {} is in manual mode: another program controls it. Close it, then switch NVIDIA fan control off and on",
                        i + 1
                    ));
                }
                // Sleep and driver resets put the fan back on automatic. The engine repeats its
                // duty every 10 s, so one loss mends itself; losing it again at once is a fight.
                lost = true;
                self.owned[i] = (policy == 1).then_some(target);
            }
            let mut rpm = Rpm { version: (1 << 24) | size_of::<Rpm>() as u32, fan: i as u32, speed: 0 };
            check(unsafe { (self.api.rpm)(self.api.dev, &mut rpm) }, "Fan RPM")?;
            let speed = self.query(self.api.speed, i, "Fan speed")?;
            out.push(Fan {
                id: format!("gpu.fan{}", i + 1),
                default_name: format!("GPU_FAN{}", i + 1),
                rpm: Some(rpm.speed as f32),
                duty: speed as f32,
                manual: policy == 1,
                controllable: true,
                linked: None,
                pump: false,
                builtin: false,
                gpu_limits: Some(self.limits),
            });
        }
        if lost {
            if self.lost.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
                return Err("another program keeps changing the GPU fans. Close it, then switch NVIDIA fan control off and on".into());
            }
            self.lost = Some(Instant::now());
        }
        Ok(out)
    }

    pub fn describe(&self) -> String {
        format!("{} NVML fans · {}–{}% · 0% returns control to NVIDIA", self.owned.len(), self.limits[0], self.limits[1])
    }

    fn reset(&mut self, i: usize) -> Result<()> {
        check(unsafe { (self.api.reset)(self.api.dev, i as u32) }, "Restore driver")?;
        if self.policy(i)? != 0 {
            return Err(format!("GPU fan {}: AUTO not verified", i + 1));
        }
        self.owned[i] = None;
        if let Some(c) = &mut self.claims {
            c.release(i);
        }
        Ok(())
    }

    pub fn apply(&mut self, id: &str, duty: Option<f32>) -> Result<()> {
        let i = id
            .strip_prefix("gpu.fan")
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .filter(|&n| n < self.owned.len())
            .ok_or("Unknown GPU fan")?;
        let Some(pct) = command(duty, self.limits)? else {
            return if self.owned[i].is_some() { self.reset(i) } else { Ok(()) };
        };
        if self.owned[i].is_none() {
            if self.policy(i)? != 0 {
                return Err("GPU fan already in manual mode".into());
            }
            // Verify the release API before the first manual write on this channel.
            if !self.verified[i] {
                self.reset(i)?;
                self.verified[i] = true;
            }
        }
        if let Some(c) = &mut self.claims {
            c.take(i, Vec::new());
        }
        self.owned[i] = Some(pct);
        check(unsafe { (self.api.set)(self.api.dev, i as u32, pct) }, "Set fan speed")
    }

    pub fn release(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        for i in 0..self.owned.len() {
            if self.owned[i].is_some() {
                if let Err(e) = self.reset(i) {
                    errors.push(format!("fan {}: {e}", i + 1));
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors.join(", ")) }
    }
}

fn matches_owner(own: Option<u32>, policy: u32, target: u32) -> bool {
    match own {
        None => policy == 0, // target may still read 30% at zero RPM
        Some(value) => policy == 1 && target == value,
    }
}

fn command(duty: Option<f32>, [lo, hi]: [u32; 2]) -> Result<Option<u32>> {
    match duty {
        None | Some(0.0) => Ok(None),
        Some(v) if v.is_finite() && v > 0.0 => Ok(Some((v.round() as u32).clamp(lo, hi))),
        _ => Err("Invalid GPU duty".into()),
    }
}

#[derive(Default)]
pub(super) struct Session {
    fans: Option<Fans>,
    fault: Option<String>,
    enabled: bool,
}

impl Session {
    pub fn toggle(&mut self, on: bool, paired: bool) {
        if on == self.enabled {
            return;
        }
        if !self.restore() {
            return;
        }
        self.enabled = on;
        self.fans = None;
        self.fault = None;
        if on {
            if !paired {
                self.fail("No matching primary NVML temperature sensor".into());
                return;
            }
            match Fans::open() {
                Ok(f) => self.fans = Some(f),
                Err(e) => self.fail(e),
            }
        }
    }

    pub fn status(&self) -> Option<(bool, String)> {
        if let Some(e) = &self.fault {
            return Some((false, e.clone()));
        }
        self.fans.as_ref().map(|f| (true, f.describe()))
    }

    pub fn fail(&mut self, error: String) {
        crate::log(format!("NVIDIA control suspended: {error}"));
        self.fault = Some(error);
        self.restore();
    }

    pub fn poll(&mut self, sensors: &[super::Sensor], out: &mut Vec<Fan>) {
        if self.fault.is_some() {
            self.restore();
            return;
        }
        let Some(fans) = self.fans.as_mut() else { return };
        if !sensors.iter().any(|s| s.id == "gpu" && (1.0..=125.0).contains(&s.value)) {
            self.fail("GPU temperature unavailable. Check AUTO before re-enabling.".into());
            return;
        }
        match fans.read() {
            Ok(values) => out.extend(values),
            Err(e) => self.fail(e),
        }
    }

    pub fn apply(&mut self, id: &str, value: Option<f32>) -> Result<()> {
        if self.fault.is_some() {
            return Err("GPU control suspended".into());
        }
        let result = self.fans.as_mut().ok_or("GPU control disabled")?.apply(id, value);
        if let Err(e) = &result {
            self.fail(e.clone());
        }
        result
    }

    pub fn restore(&mut self) -> bool {
        if let Some(fans) = self.fans.as_mut() {
            if let Err(e) = fans.release() {
                let message = format!("AUTO unverified! {e}");
                if self.fault.as_ref() != Some(&message) {
                    crate::log(&message);
                }
                self.fault = Some(message);
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn zero_releases_and_nonzero_respects_driver_limits() {
        for (input, expected) in [(None, None), (Some(0.), None), (Some(1.), Some(30)), (Some(50.), Some(50)), (Some(105.), Some(100))] {
            assert_eq!(command(input, [30, 100]), Ok(expected));
        }
        assert!(command(Some(f32::NAN), [30, 100]).is_err());
    }
    #[test]
    fn auto_target_is_not_a_command() {
        assert!(matches_owner(None, 0, 30));
        assert!(matches_owner(Some(50), 1, 50));
        assert!(!matches_owner(None, 1, 50));
        assert!(!matches_owner(Some(50), 0, 30));
    }

    // Exercise the real control path with an in-memory device. No NVML initialization.
    #[derive(Default)]
    struct Mock {
        manual: [u32; 3],
        fail_reset: Option<u32>,
        writes: Vec<(u32, u32)>,
    }
    unsafe extern "C" fn policy(d: Dev, i: u32, v: *mut u32) -> i32 {
        unsafe {
            *v = (*d.cast::<Mock>()).manual[i as usize];
        }
        0
    }
    unsafe extern "C" fn reset(d: Dev, i: u32) -> i32 {
        let mock = unsafe { &mut *d.cast::<Mock>() };
        if mock.fail_reset == Some(i) {
            return 4;
        }
        mock.manual[i as usize] = 0;
        0
    }
    unsafe extern "C" fn set(d: Dev, i: u32, pct: u32) -> i32 {
        let mock = unsafe { &mut *d.cast::<Mock>() };
        mock.manual[i as usize] = 1;
        mock.writes.push((i, pct));
        0
    }
    unsafe extern "C" fn target(d: Dev, i: u32, v: *mut u32) -> i32 {
        let m = unsafe { &*d.cast::<Mock>() };
        unsafe { *v = m.writes.iter().rev().find(|w| w.0 == i).map_or(30, |w| w.1) };
        0
    }
    unsafe extern "C" fn rpm(_: Dev, _: *mut Rpm) -> i32 {
        0
    }
    fn rig(mock: &mut Mock) -> Fans {
        Fans {
            api: Api { dev: std::ptr::from_mut(mock).cast(), speed: policy, policy, target, rpm, set, reset },
            limits: [30, 100],
            owned: vec![None; 3],
            verified: vec![false; 3],
            claims: None,
            lost: None,
        }
    }
    #[test]
    fn three_channels_and_release() {
        let mut m = Mock::default();
        let mut f = rig(&mut m);
        for i in 0..3 {
            let id = format!("gpu.fan{}", i + 1);
            f.apply(&id, Some(50.)).unwrap();
            assert_eq!(m.writes.last(), Some(&(i, 50)));
            assert_eq!(m.manual.iter().sum::<u32>(), 1);
            f.apply(&id, Some(0.)).unwrap();
            assert_eq!(m.manual, [0; 3]);
        }
        assert_eq!(m.writes.len(), 3);
    }
    #[test]
    fn preflight_denial_and_external_manual_block_writes() {
        let mut m = Mock { fail_reset: Some(0), ..Mock::default() };
        m.manual[2] = 1;
        let mut f = rig(&mut m);
        assert!(f.apply("gpu.fan1", Some(50.)).is_err());
        assert!(f.apply("gpu.fan3", Some(50.)).is_err());
        f.release().unwrap();
        assert_eq!(m.manual, [0, 0, 1]);
        assert!(m.writes.is_empty());
    }
    #[test]
    fn a_driver_reset_is_retaken_but_a_fight_is_not() {
        let mut m = Mock::default();
        let mut f = rig(&mut m);
        f.apply("gpu.fan1", Some(50.)).unwrap();
        assert!(f.read().unwrap()[0].manual);
        m.manual[0] = 0; // sleep, driver reset
        assert!(!f.read().unwrap()[0].manual);
        f.apply("gpu.fan1", Some(50.)).unwrap();
        assert!(f.read().unwrap()[0].manual);
        m.manual[0] = 0;
        assert!(f.read().is_err());
        f.lost = Some(Instant::now() - Duration::from_secs(60));
        f.apply("gpu.fan1", Some(50.)).unwrap();
        m.manual[0] = 0;
        assert!(f.read().is_ok());
    }
    #[test]
    fn partial_release_retries_only_pending_channel() {
        let mut m = Mock::default();
        let mut f = rig(&mut m);
        f.apply("gpu.fan1", Some(12.)).unwrap();
        f.apply("gpu.fan2", Some(50.)).unwrap();
        assert_eq!(m.writes, vec![(0, 30), (1, 50)]);
        m.fail_reset = Some(0);
        assert!(f.release().is_err());
        assert_eq!(m.manual, [1, 0, 0]);
        m.fail_reset = None;
        f.release().unwrap();
        assert_eq!(m.manual, [0; 3]);
    }
}
