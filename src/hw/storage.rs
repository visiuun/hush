//! SSD temperatures through Windows' storage driver. Based on the patch DejikoRU contributed in
//! issue #3. Read-only, no extra driver. Hard disks are left out: asking one for its temperature
//! every few seconds could keep it from spinning down.

use super::Sensor;
use super::poll::{Poller, Reading};
use std::fs::{File, OpenOptions};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::time::Duration;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::QueryDosDeviceW;
use windows::Win32::System::IO::DeviceIoControl;

const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
// STORAGE_PROPERTY_ID
const DEVICE: u32 = 0;
const SEEK_PENALTY: u32 = 7;
const ADAPTER_PROTOCOL: u32 = 49;
const DEVICE_PROTOCOL: u32 = 50;
const ADAPTER_TEMPERATURE: u32 = 51;
const DEVICE_TEMPERATURE: u32 = 52;
// STORAGE_BUS_TYPE
const RAID: u32 = 8;
const VIRTUAL: u32 = 14;
const FILE_BACKED: u32 = 15;
const SPACES: u32 = 16;
const NVME: u32 = 17;

/// Readings may fail this many times in a row before a drive's temperature disappears.
const MAX_FAILURES: u32 = 3;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn string_at(b: &[u8], field: usize) -> Option<String> {
    let offset = u32_at(b, field).filter(|&o| o != 0)? as usize;
    let s = b.get(offset..)?.split(|&c| c == 0).next()?;
    let s = String::from_utf8_lossy(s).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Sends a STORAGE_PROPERTY_QUERY given as 32-bit words.
fn query(file: &File, input: &[u32]) -> Option<Vec<u8>> {
    let mut out = vec![0u8; 4096];
    let mut n = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(input.as_ptr().cast()),
            size_of_val(input) as u32,
            Some(out.as_mut_ptr().cast()),
            out.len() as u32,
            Some(&mut n),
            None,
        )
        .ok()?;
    }
    out.truncate(n as usize);
    Some(out)
}

fn plausible(t: f32) -> Option<f32> {
    (1.0..=125.0).contains(&t).then_some(t)
}

/// STORAGE_TEMPERATURE_DATA_DESCRIPTOR: the composite sensor (index 0), else the hottest one.
fn parse_temperatures(b: &[u8]) -> Option<f32> {
    let count = u16_at(b, 12)? as usize;
    let read = |i: usize| {
        let at = 24 + i * 16;
        Some((u16_at(b, at)?, plausible(u16_at(b, at + 2)? as i16 as f32)?))
    };
    let all: Vec<(u16, f32)> = (0..count).filter_map(read).collect();
    all.iter().find(|(i, _)| *i == 0).map(|(_, t)| *t).or_else(|| all.iter().map(|(_, t)| *t).reduce(f32::max))
}

/// STORAGE_PROTOCOL_DATA_DESCRIPTOR holding the NVMe SMART / Health log.
fn parse_health_log(b: &[u8]) -> Option<f32> {
    let offset = u32_at(b, 24)? as usize;
    if !(40..4096).contains(&offset) || u32_at(b, 28)? < 512 {
        return None;
    }
    plausible((u16_at(b, 8 + offset + 1)? as f32 - 273.15).round())
}

fn health_log(file: &File, property: u32) -> Option<f32> {
    // ProtocolTypeNvme (3), NVMeDataTypeLogPage (2), log 2, then 512 bytes at offset 40.
    let mut input = [0u32; 140];
    input[..8].copy_from_slice(&[property, 0, 3, 2, 2, 0, 40, 512]);
    parse_health_log(&query(file, &input)?)
}

struct Drive {
    file: File,
    id: String,
    name: String,
    nvme: bool,
    /// The method that worked last, tried first.
    method: usize,
    last: Option<f32>,
    failures: u32,
}

/// Stable across reboots and disk renumbering; the serial itself stays private.
fn drive_id(nvme: bool, model: &str, serial: Option<&str>, number: u32) -> String {
    let prefix = if nvme { "nvme" } else { "ssd" };
    match serial {
        Some(s) => {
            let h = format!("{model}:{s}").bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3));
            format!("{prefix}.{h:016x}")
        }
        None => format!("{prefix}{number}"),
    }
}

fn disk_numbers() -> Vec<u32> {
    let mut buf = vec![0u16; 1 << 18];
    let n = unsafe { QueryDosDeviceW(None, Some(&mut buf)) } as usize;
    let mut v: Vec<u32> = String::from_utf16_lossy(&buf[..n]).split('\0').filter_map(|s| s.strip_prefix("PhysicalDrive")?.parse().ok()).collect();
    v.sort_unstable();
    v
}

impl Drive {
    fn open(number: u32) -> Option<Self> {
        // No access rights needed for queries, so this never conflicts with other users of the disk.
        let file = OpenOptions::new().access_mode(0).share_mode(3).open(format!(r"\\.\PhysicalDrive{number}")).ok()?;
        let d = query(&file, &[DEVICE, 0, 0])?;
        let bus = u32_at(&d, 28)?;
        let nvme = bus == NVME;
        if matches!(bus, RAID | VIRTUAL | FILE_BACKED | SPACES) {
            return None;
        }
        // DEVICE_SEEK_PENALTY_DESCRIPTOR: only drives that say they have no moving parts.
        if !nvme && query(&file, &[SEEK_PENALTY, 0, 0])?.get(8) != Some(&0) {
            return None;
        }
        let name = string_at(&d, 16).unwrap_or_else(|| format!("Disk {number}"));
        let id = drive_id(nvme, &name, string_at(&d, 24).as_deref(), number);
        Some(Self { file, id, name, nvme, method: 0, last: None, failures: 0 })
    }

    fn measure(&self, method: usize) -> Option<f32> {
        match method {
            0 => parse_temperatures(&query(&self.file, &[DEVICE_TEMPERATURE, 0, 0])?),
            1 => parse_temperatures(&query(&self.file, &[ADAPTER_TEMPERATURE, 0, 0])?),
            2 if self.nvme => health_log(&self.file, DEVICE_PROTOCOL),
            3 if self.nvme => health_log(&self.file, ADAPTER_PROTOCOL),
            _ => None,
        }
    }

    fn read(&mut self) -> Option<f32> {
        let found = (0..4).map(|i| (self.method + i) % 4).find_map(|m| self.measure(m).map(|t| (m, t)));
        match found {
            Some((m, t)) => (self.method, self.last, self.failures) = (m, Some(t), 0),
            None => {
                self.failures += 1;
                if self.failures >= MAX_FAILURES {
                    self.last = None;
                }
            }
        }
        self.last
    }
}

fn discover() -> Vec<Drive> {
    let mut drives: Vec<Drive> = disk_numbers().into_iter().filter_map(Drive::open).filter_map(|mut d| d.read().map(|_| d)).collect();
    // Two drives of the same model need telling apart, and some bridges repeat serials.
    let names: Vec<String> = drives.iter().map(|d| d.name.clone()).collect();
    let ids: Vec<String> = drives.iter().map(|d| d.id.clone()).collect();
    for (i, d) in drives.iter_mut().enumerate() {
        let same = names[..i].iter().filter(|n| **n == names[i]).count();
        if same > 0 {
            d.name = format!("{} #{}", names[i], same + 1);
        }
        if ids[..i].contains(&ids[i]) {
            d.id = format!("{}.{i}", ids[i]);
        }
    }
    drives
}

pub fn start() -> Poller {
    Poller::start("storage", Duration::from_secs(5), || {
        let mut drives = discover();
        if drives.is_empty() {
            return Err("no SSD reports a temperature".into());
        }
        let text = drives.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(", ");
        Ok(move || -> Reading {
            let sensors = drives
                .iter_mut()
                .filter_map(|d| d.read().map(|value| Sensor { id: d.id.clone(), name: d.name.clone(), group: "Storage".into(), value }))
                .collect();
            Ok((sensors, text.clone()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temperature_descriptor_prefers_the_composite_sensor() {
        let mut b = vec![0u8; 24 + 32];
        b[12] = 2;
        b[24] = 1;
        b[26] = 60;
        b[42] = 45;
        assert_eq!(parse_temperatures(&b), Some(45.0));
        b[42] = 0; // composite missing
        assert_eq!(parse_temperatures(&b), Some(60.0));
        b[12] = 200; // more entries than bytes
        assert_eq!(parse_temperatures(&b), Some(60.0));
        assert_eq!(parse_temperatures(&[]), None);
    }

    #[test]
    fn health_log_is_kelvin() {
        let mut b = vec![0u8; 8 + 40 + 512];
        b[24] = 40;
        b[28..32].copy_from_slice(&512u32.to_le_bytes());
        b[49..51].copy_from_slice(&325u16.to_le_bytes());
        assert_eq!(parse_health_log(&b), Some(52.0));
        assert_eq!(parse_health_log(&b[..40]), None);
    }

    /// Needs a real SSD: `cargo test ssd -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn ssd_temperatures_on_this_pc() {
        let mut drives = discover();
        for d in &mut drives {
            let t = d.read();
            println!("{} {} {t:?} (method {})", d.id, d.name, d.method);
        }
        assert!(!drives.is_empty());
    }
}
