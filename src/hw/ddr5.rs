//! DDR5 module temperatures: the SPD5118 hub on each module, over the SMBus of AMD chipsets.
//! Registers and addresses worked out and tested by DejikoRU (issue #3). Only ever reads.

use super::Sensor;
use super::pawnio::{self, GlobalMutex, Module};
use super::poll::{Poller, Reading};
use std::time::Duration;

const READ: u64 = 1;
const BYTE_DATA: u64 = 2;
const WORD_DATA: u64 = 3;

const REG_TYPE: u64 = 0x00; // 0x51, 0x18
const REG_CAPABILITY: u64 = 0x05; // bit 1: has a temperature sensor
const REG_CONFIG: u64 = 0x1A; // bit 0: sensor switched off
const REG_TEMP: u64 = 0x31;

/// Read failures in a row before giving up on the bus.
const MAX_FAILURES: u32 = 5;

struct Modules {
    smbus: Module,
    lock: GlobalMutex,
    addresses: Vec<u64>,
}

fn xfer(smbus: &Module, address: u64, register: u64, size: u64) -> Result<u16, String> {
    smbus.call1("ioctl_smbus_xfer", &[address, READ, register, size]).map(|v| v as u16)
}

/// Two's complement in bits 2–12, 0.25 °C each.
fn celsius(raw: u16) -> f32 {
    (((raw << 3) as i16) >> 5) as f32 * 0.25
}

impl Modules {
    fn open() -> Result<Self, String> {
        if !pawnio::installed() {
            return Err("PawnIO driver is not installed".into());
        }
        let lock = GlobalMutex::open(GlobalMutex::SMBUS).ok_or("SMBus mutex unavailable")?;
        let smbus = Module::load(pawnio::SMBUS_PIIX4).map_err(|e| format!("no supported AMD SMBus controller ({e})"))?;
        let mut me = Self { smbus, lock, addresses: Vec::new() };
        me.addresses = {
            let _g = me.lock.lock(500).ok_or("SMBus busy")?;
            (0x50..=0x57).filter(|&a| me.has_sensor(a)).collect()
        };
        if me.addresses.is_empty() {
            return Err("no DDR5 modules with a temperature sensor found".into());
        }
        Ok(me)
    }

    fn has_sensor(&self, a: u64) -> bool {
        let read = |reg, size| xfer(&self.smbus, a, reg, size).ok();
        read(REG_TYPE, WORD_DATA).map(u16::swap_bytes) == Some(0x5118)
            && read(REG_CAPABILITY, BYTE_DATA).is_some_and(|v| v & 2 != 0)
            && read(REG_CONFIG, BYTE_DATA).is_some_and(|v| v & 1 == 0)
    }

    fn read(&self) -> Result<Vec<Sensor>, String> {
        let _g = self.lock.lock(500).ok_or("SMBus busy")?;
        let mut v = Vec::new();
        for (i, &a) in self.addresses.iter().enumerate() {
            let value = celsius(xfer(&self.smbus, a, REG_TEMP, WORD_DATA)?);
            if (1.0..=125.0).contains(&value) {
                v.push(Sensor { id: format!("dimm{a:02x}"), name: format!("DDR5 module {}", i + 1), group: "Memory".into(), value });
            }
        }
        Ok(v)
    }
}

pub fn start() -> Poller {
    Poller::start("ddr5", Duration::from_secs(2), || {
        let modules = Modules::open()?;
        let (mut last, mut failures) = (Vec::new(), 0);
        Ok(move || -> Reading {
            match modules.read() {
                Ok(v) => (last, failures) = (v, 0),
                Err(e) if failures + 1 >= MAX_FAILURES => return Err(format!("stopped: {e}")),
                Err(_) => failures += 1,
            }
            Ok((last.clone(), format!("{} module(s) over the SMBus", modules.addresses.len())))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::celsius;

    #[test]
    fn spd5118_temperature() {
        assert_eq!(celsius(0x0308), 48.5);
        assert_eq!(celsius(0x0310), 49.0);
        assert_eq!(celsius(0x1FFC), -0.25);
    }
}
