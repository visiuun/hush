//! Slow sensor sources (drives, memory modules) read on their own thread, so a device that
//! takes its time never holds up the fans.

use super::Sensor;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Readings older than this (or three missed rounds, for slow intervals) are dropped: a curve
/// must not follow a frozen temperature.
const STALE: Duration = Duration::from_secs(15);

struct Report {
    sensors: Vec<Sensor>,
    status: Result<String, String>,
    at: Instant,
}

pub struct Poller(Arc<Mutex<Report>>, Duration);

/// One round of readings and a line for the hardware list.
pub type Reading = Result<(Vec<Sensor>, String), String>;

impl Poller {
    /// `open` finds the devices and returns the function that reads them. Both run on the
    /// worker, which ends when reading fails for good or the `Poller` is dropped.
    pub fn start<R: FnMut() -> Reading>(name: &str, every: Duration, open: impl FnOnce() -> Result<R, String> + Send + 'static) -> Self {
        let shared = Arc::new(Mutex::new(Report { sensors: Vec::new(), status: Ok("looking…".into()), at: Instant::now() }));
        let weak = Arc::downgrade(&shared);
        let spawned = std::thread::Builder::new().name(format!("hush-{name}")).spawn(move || {
            let publish = |r: Reading| {
                let Some(s) = weak.upgrade() else { return false };
                let mut s = s.lock();
                s.at = Instant::now();
                let ok = r.is_ok();
                (s.sensors, s.status) = match r {
                    Ok((v, text)) => (v, Ok(text)),
                    Err(e) => (Vec::new(), Err(e)),
                };
                ok
            };
            match open() {
                Ok(mut read) => {
                    while publish(read()) {
                        std::thread::sleep(every);
                    }
                }
                Err(e) => {
                    publish(Err(e));
                }
            }
        });
        if let Err(e) = spawned {
            shared.lock().status = Err(e.to_string());
        }
        Self(shared, STALE.max(every * 3))
    }

    pub fn sensors(&self) -> Vec<Sensor> {
        let r = self.0.lock();
        if r.at.elapsed() > self.1 { Vec::new() } else { r.sensors.clone() }
    }

    pub fn status(&self) -> (bool, String) {
        let r = self.0.lock();
        match &r.status {
            Ok(_) if r.at.elapsed() > self.1 => (false, "not answering".into()),
            Ok(s) => (true, s.clone()),
            Err(e) => (false, e.clone()),
        }
    }
}
