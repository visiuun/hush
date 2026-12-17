//! Opt-in firmware control for the CHUWI AuBox 8745HS (issue #2).
//! The same fan is accessible through the EC. Only one backend may own it.

use super::{ChipReading, SuperIo, ec, lpc::BiosState, nbfc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use wmi::WMIConnection;

const INSTANCE: &str = r"ACPI\PNP0C14\IP3POWERSWITCH_0";
const AUTO: u8 = 101;
const FAN: u8 = 1;

#[derive(Deserialize)]
struct PowerSwitchInterface {
    #[serde(rename = "__Path")]
    path: String,
    #[serde(rename = "InstanceName")]
    instance: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct GetFan {
    fan_number: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SetFan {
    fan_number: u8,
    fan_duty: u8,
}

impl SetFan {
    fn new(duty: Option<f32>) -> Self {
        // 0 is a requested stop. Only handing control back may send 101.
        Self {
            fan_number: FAN,
            fan_duty: duty.map_or(AUTO, |d| d.clamp(0.0, 100.0).round() as u8),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct GetTemp {
    hw_temp_type: u8,
}

type Reply = HashMap<String, serde_json::Value>;

/// The firmware acknowledges a write with `ResultStatus` 0. It has no `ReturnValue`: WMI driver
/// methods don't return one, and the `True` PowerShell shows is added by `Invoke-CimMethod`.
fn check_reply(method: &str, reply: &Reply) -> Result<(), String> {
    let acknowledged = match reply.get("ResultStatus") {
        Some(v) => v.as_u64() == Some(0),
        None => method != "SetFanControl",
    };
    if acknowledged && reply.get("ReturnValue").and_then(|v| v.as_bool()) != Some(false) {
        return Ok(());
    }
    let mut got: Vec<String> = reply.iter().map(|(k, v)| format!("{k}={v}")).collect();
    got.sort();
    Err(format!("IP3 {method} failed ({})", if got.is_empty() { "empty reply".into() } else { got.join(", ") }))
}

fn reading(rpm: &Reply, temp: Option<&Reply>, commanded: Option<u8>) -> Result<ChipReading, String> {
    // GetFanControl calls its tach reading FanDuty. Only the setter uses percentages.
    let rpm = rpm
        .get("FanDuty")
        .and_then(|v| v.as_u64())
        .filter(|&n| n < 0xffff)
        .ok_or("IP3: invalid RPM")?;
    // Excludes the firmware's 0x7fffffff unsupported-sensor sentinel.
    let temp = temp.and_then(|t| t.get("Temp")?.as_u64()).filter(|t| (1..=125).contains(t));
    Ok(ChipReading {
        rpm: vec![Some(rpm as f32)],
        duty: vec![commanded.unwrap_or_default() as f32],
        cpu_temp: temp.map(|t| t as f32),
        ..Default::default()
    })
}

struct Ip3 {
    wmi: WMIConnection,
    path: String,
    commanded: Option<u8>,
    state: BiosState,
    last: Option<(f32, f32)>,
    held: u8,
}

pub(super) fn probe() -> Result<Box<dyn SuperIo>, String> {
    if !nbfc::is_aubox(&ec::system_product()) {
        return Err("IP3 requires a CHUWI AuBox with Ryzen 7 8745HS".into());
    }
    let wmi = WMIConnection::with_namespace_path(r"ROOT\WMI").map_err(|e| format!("IP3 WMI: {e}"))?;
    let devices: Vec<PowerSwitchInterface> = wmi.query().map_err(|e| format!("IP3 PowerSwitchInterface: {e}"))?;
    let device = devices
        .into_iter()
        .find(|d| d.instance.eq_ignore_ascii_case(INSTANCE))
        .ok_or("IP3 firmware instance missing")?;
    let mut chip = Ip3 {
        wmi,
        path: device.path,
        commanded: None,
        state: BiosState::load("ip3".into(), 1),
        last: None,
        held: 0,
    };
    // Recover a fan left in manual mode by an interrupted run. Otherwise probing only reads.
    // If that fails the fan stays marked as taken, and the engine's first BIOS write tries again.
    if let Err(e) = chip.apply(0, None) {
        crate::log(format!("IP3 could not restore BIOS control at start: {e}"));
    }
    chip.read()?;
    Ok(Box::new(chip))
}

impl Ip3 {
    fn call(&self, method: &str, args: impl Serialize) -> Result<Reply, String> {
        let reply = self
            .wmi
            .exec_instance_method::<PowerSwitchInterface, Reply>(&self.path, method, args)
            .map_err(|e| format!("IP3 {method}: {e}"))?;
        check_reply(method, &reply)?;
        Ok(reply)
    }
}

impl SuperIo for Ip3 {
    fn name(&self) -> String {
        "IP3 WMI · CHUWI AuBox".into()
    }

    fn fans(&self) -> usize {
        1
    }
    fn builtin(&self) -> bool {
        true
    }
    fn label(&self, _: usize) -> String {
        "CPU Fan".into()
    }
    fn is_manual(&self, _: usize) -> bool {
        self.state.is_taken(0)
    }

    fn read(&mut self) -> Result<ChipReading, String> {
        let rpm = self.call("GetFanControl", GetFan { fan_number: FAN })?;
        let temp = self.call("GetHwTemp", GetTemp { hw_temp_type: 1 }).ok();
        let mut r = reading(&rpm, temp.as_ref(), self.commanded)?;
        // Same one-off 8000 RPM readings as through the EC, seen while the fan stops.
        if let Some(v) = r.rpm[0] {
            r.rpm[0] = Some(ec::deglitch(&mut self.last, &mut self.held, r.duty[0], v).1);
        }
        Ok(r)
    }

    fn apply(&mut self, _: usize, duty: Option<f32>) -> Result<(), String> {
        if duty.is_some() {
            // Record ownership before sending the command, even if the reply is lost.
            self.state.take(0, vec![AUTO]);
        } else if !self.state.is_taken(0) {
            return Ok(());
        }
        let command = SetFan::new(duty);
        self.call("SetFanControl", &command)?;
        self.commanded = duty.map(|_| command.fan_duty);
        if duty.is_none() {
            self.state.release(0);
        }
        Ok(())
    }

    fn restore_all(&mut self) {
        if let Err(e) = self.apply(0, None) {
            crate::log(format!("IP3 failed to restore BIOS control: {e}"));
        }
    }

    fn dump(&mut self) -> Result<String, String> {
        let r = self.read()?;
        Ok(format!(
            "fan1: command={:?} rpm={:?} CPU={:?}",
            self.commanded, r.rpm[0], r.cpu_temp
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_commands_reserve_101_for_bios() {
        for (duty, expected) in [
            (Some(0.0), 0),
            (Some(7.0), 7),
            (Some(49.7), 50),
            (Some(101.0), 100),
            (None, 101),
        ] {
            assert_eq!(
                serde_json::to_value(SetFan::new(duty)).unwrap(),
                serde_json::json!({"FanNumber": 1, "FanDuty": expected})
            );
        }
    }

    #[test]
    fn ip3_telemetry_separates_rpm_and_command() {
        let rpm = serde_json::from_str(r#"{"FanDuty":1583}"#).unwrap();
        let temp = serde_json::from_str(r#"{"Temp":49}"#).unwrap();
        let r = reading(&rpm, Some(&temp), Some(7)).unwrap();
        assert_eq!(r.rpm, [Some(1583.0)]);
        assert_eq!(r.duty, [7.0]);
        assert_eq!(r.cpu_temp, Some(49.0));
        let invalid = serde_json::from_str(r#"{"Temp":2147483647}"#).unwrap();
        assert_eq!(reading(&rpm, Some(&invalid), None).unwrap().cpu_temp, None);
    }

    #[test]
    fn require_positive_write_acknowledgement() {
        for (json, ok) in [
            // What WMI really hands over (issue #2): no ReturnValue at all.
            (r#"{"ResultStatus":0}"#, true),
            (r#"{"ResultStatus":1}"#, false),
            (r#"{"ResultStatus":0,"ReturnValue":true}"#, true),
            (r#"{"ResultStatus":1,"ReturnValue":true}"#, false),
            (r#"{"ResultStatus":0,"ReturnValue":false}"#, false),
            ("{}", false),
        ] {
            assert_eq!(check_reply("SetFanControl", &serde_json::from_str(json).unwrap()).is_ok(), ok, "{json}");
        }
        assert!(check_reply("GetFanControl", &serde_json::from_str(r#"{"FanDuty":1583}"#).unwrap()).is_ok());
    }
}
