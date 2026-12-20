//! Converts a Fan Control (Rem0o) profile into a Hush one. Only reads the file, and only takes
//! over what maps without guessing; everything else is listed as skipped.
//! Written by DejikoRU (issue #5), extended to every controller Hush shares with LibreHardwareMonitor.
use crate::config::{Config, Curve, FanMode, Mix, Profile, Source};
use crate::engine::Snapshot;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

pub fn read_json(path: &Path) -> Result<Value, String> {
    let mut buf = Vec::new();
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Expected a JSON file".into());
    }
    file.take(4_194_305).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.len() > 4_194_304 {
        return Err("JSON exceeds 4 MiB".into());
    }
    let text = if buf.starts_with(&[255, 254]) {
        if buf.len() % 2 != 0 {
            return Err("Invalid UTF-16".into());
        }
        String::from_utf16(&buf[2..].as_chunks::<2>().0.iter().map(|p| u16::from_le_bytes(*p)).collect::<Vec<_>>()).map_err(|e| e.to_string())?
    } else {
        String::from_utf8(buf).map_err(|e| e.to_string())?
    };
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
}

#[derive(Default)]
pub struct Preview {
    pub modes: BTreeMap<String, FanMode>,
    pub summary: Vec<String>,
    pub skipped: Vec<String>,
}
type Res<T> = Result<T, String>;
fn number(v: &Value, fallback: f32, min: f32, max: f32) -> Res<f32> {
    if v.is_null() {
        return Ok(fallback);
    }
    let n = if let Some(s) = v.as_str() { s.trim().parse::<f32>().ok() } else { v.as_f64().map(|x| x as f32) };
    n.filter(|x| (min..=max).contains(x)).ok_or_else(|| format!("Expected a number in {min}–{max}"))
}
fn points(g: &Value) -> Res<Vec<[f32; 2]>> {
    if g["CommandMode"].as_u64() != Some(0) {
        return Err("only percentage curves can be imported".into());
    }
    let rows = g["Points"].as_array().filter(|v| (2..=12).contains(&v.len())).ok_or("only Graph curves with 2–12 points can be imported")?;
    let mut out = Vec::new();
    for row in rows {
        let p = if let Some(t) = row.as_str() {
            let (x, y) = t.split_once(',').ok_or("Invalid Graph point")?;
            [Value::from(x), Value::from(y)]
        } else {
            let pair = row.as_array().filter(|a| a.len() == 2).ok_or("Invalid Graph point")?;
            [pair[0].clone(), pair[1].clone()]
        };
        if p.iter().any(Value::is_null) {
            return Err("Missing point value".into());
        }
        out.push([number(&p[0], 0., 20., 100.)?, number(&p[1], 0., 0., 100.)?]);
    }
    out.sort_by(|a, b| a[0].total_cmp(&b[0]));
    if out.windows(2).any(|w| w[0][0] >= w[1][0]) {
        return Err("Duplicate temperatures".into());
    }
    Ok(out)
}

fn nv_index(id: &str, kind: &str) -> Option<usize> {
    let mut it = id.split('/');
    if !it.next()?.eq_ignore_ascii_case("NVApiWrapper") || !it.next()?.starts_with("0-") || it.next()? != kind {
        return None;
    }
    let i = it.next()?.parse().ok()?;
    it.next().is_none().then_some(i)
}
/// `/lpc/<chip>/control/<n>`, or `/lpc/<chip>/<controller>/control/<n>` in newer versions. Both
/// projects number a controller's channels the same way. Only the first controller is mapped.
fn lpc_index(s: &Snapshot, id: &str, kind: &str) -> Option<usize> {
    let parts: Vec<&str> = id.strip_prefix("/lpc/")?.split('/').collect();
    let (chip, n) = match parts[..] {
        [chip, k, n] | [chip, "0", k, n] if k == kind => (chip, n),
        _ => return None,
    };
    let ours = s.chip.as_deref()?.split_whitespace().nth(1)?.replace('-', "");
    ours.eq_ignore_ascii_case(chip).then(|| n.parse().ok())?
}

/// Hush's id for a motherboard temperature, on the controllers where the two lists line up.
fn board_temp(s: &Snapshot, raw: &str) -> Option<String> {
    let i = lpc_index(s, raw, "temperature")?;
    let chip = s.chip.as_deref()?;
    let key = if chip.contains("NCT6701D") {
        match i {
            1 => "vrm",
            2 => "systin",
            21 => "cpu_board",
            26 => "cpu_package",
            _ => return None,
        }
        .to_string()
    } else if chip.starts_with("ITE ") {
        format!("temp{}", i + 1)
    } else {
        return None;
    };
    Some(format!("mb.{key}"))
}

fn nv_range(s: &Snapshot, id: &str) -> Option<[u32; 2]> {
    s.fan(id).filter(|f| f.controllable)?.gpu_limits
}

fn sources(fc: &Value, g: &Value, s: &Snapshot) -> Res<Source> {
    let id = g["SelectedTempSource"]["Identifier"].as_str().ok_or("has no temperature source")?;
    let list = if id.starts_with("Mix/") {
        let mix = fc["CustomSensors"].as_array().ok_or("Missing Mix")?.iter().find(|m| m["Identifier"].as_str() == Some(id)).ok_or("Missing Mix")?;
        if mix["SelectedMixFunction"].as_u64() != Some(1) {
            return Err("only Hottest mixes can be imported".into());
        }
        mix["SelectedSensors"]
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 64)
            .ok_or("Invalid Mix")?
            .iter()
            .map(|x| x["Identifier"].as_str().ok_or("Missing sensor ID"))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        vec![id]
    };
    let mut sensors = Vec::new();
    let disks: Vec<_> = s.sensors.iter().filter(|t| t.id.starts_with("nvme.")).map(|t| t.id.clone()).collect();
    let n = list.iter().filter(|x| x.starts_with("/nvme/")).count();
    if n > 0 && (disks.len() != n || !(0..n).all(|i| list.contains(&format!("/nvme/{i}/temperature/0").as_str()))) {
        return Err("its NVMe drives don't match the ones Hush sees (SSD temperatures on?)".into());
    }
    for raw in list {
        if raw.starts_with("/nvme/") {
            continue;
        }
        let nvml = s.backends.iter().any(|(n, ok, t)| n == "GPU" && *ok && t.contains("NVML"));
        let dimm = raw.strip_prefix("/memory/dimm/").and_then(|v| v.strip_suffix("/temperature/0")).and_then(|v| v.parse::<u8>().ok());
        let key = if nvml && (nv_index(raw, "sensor") == Some(0) || raw == "/gpu-nvidia/0/temperature/0") {
            "gpu".to_owned()
        } else if raw.starts_with("/amdcpu/0/temperature/") || raw.starts_with("/intelcpu/0/temperature/") {
            "cpu".to_owned()
        } else if let Some(slot) = dimm.filter(|v| *v < 8) {
            format!("dimm5{slot}")
        } else {
            board_temp(s, raw).ok_or_else(|| format!("no match for its temperature source {raw}"))?
        };
        if s.sensor(&key).is_none() {
            return Err(match key.strip_prefix("dimm") {
                Some(_) => "DDR5 temperatures are off or not ready".into(),
                None => format!("sensor {key} is not available"),
            });
        }
        if !sensors.contains(&key) {
            sensors.push(key)
        }
    }
    if n > 0 {
        sensors.extend(disks)
    }
    if sensors.is_empty() {
        return Err("Missing source".into());
    }
    Ok(Source { sensors, mix: Mix::Max })
}

fn convert(fc: &Value, c: &Value, s: &Snapshot) -> Res<(String, String, FanMode)> {
    let id = c["Identifier"].as_str().ok_or("Missing control ID")?;
    let (fan, label, gpu, pump) = if let Some(i) = nv_index(id, "control") {
        let id = format!("gpu.fan{}", i + 1);
        let [lo, _] = nv_range(s, &id).ok_or("NVIDIA fan control is off in Hush, or the card has no such fan")?;
        (id, format!("GPU_FAN{}", i + 1), Some(lo as f32), None)
    } else {
        let i = lpc_index(s, id, "control").ok_or("not a header Hush knows")?;
        let f = s.fan(&format!("fan{}", i + 1)).ok_or("not a header Hush knows")?;
        if !f.controllable {
            return Err(format!("{} can't be controlled on its own", f.header));
        }
        if f.hidden {
            return Err(format!("{} is hidden", f.header));
        }
        (f.id.clone(), f.header.clone(), None, f.pump_floor)
    };
    if number(&c["SelectedOffset"], 0., -100., 100.)? != 0. || number(&c["MaximumPercent"], 100., 0., 100.)? != 100. {
        return Err("uses an offset or a reduced maximum".into());
    }
    let floor = number(&c["MinimumPercent"], 0., 0., 100.)?;
    if c["ManualControl"].as_bool() == Some(true) {
        if c["ManualControlValue"].is_null() {
            return Err("Missing fixed duty".into());
        }
        let duty = number(&c["ManualControlValue"], 0., floor, 100.)?;
        if duty < pump.unwrap_or(0.) || (duty == 0. && gpu.is_none()) || (duty > 0. && duty < gpu.unwrap_or(0.)) {
            return Err("its fixed duty is below what Hush allows on this header".into());
        }
        return Ok((fan, label, FanMode::Fixed { duty }));
    }
    let name = c["SelectedFanCurve"]["Name"].as_str().ok_or("has no curve")?;
    let mut found = fc["FanCurves"].as_array().ok_or("Missing curves")?.iter().filter(|g| g["Name"].as_str() == Some(name));
    let g = found.next().ok_or("Curve not found")?;
    if found.next().is_some() {
        return Err("Ambiguous curve name".into());
    }
    let pts = points(g)?;
    let source = sources(fc, g, s)?;
    let stop = number(&c["SelectedStop"], 0., 0., 100.)?;
    let zero = floor == 0. && pts.iter().any(|p| p[1] == 0. || p[1] < stop);
    if gpu.is_none() && pump.is_none() && zero {
        return Err("its curve stops the fan: set that one up by hand (Zero RPM)".into());
    }
    let floor = if floor > 0.0 { floor.max(gpu.unwrap_or(0.0)) } else { 0.0 };
    let curve = Curve {
        source,
        points: pts,
        hysteresis: number(&g["HysteresisConfig"]["HysteresisValueDown"], 0., 0., 10.)?,
        smoothing: 0.,
        lookahead: 0.,
        ramp_up: number(&c["SelectedCommandStepUp"], 25., 1., 100.)?,
        ramp_down: number(&c["SelectedCommandStepDown"], 5., 0.5, 50.)?,
        min_duty: floor.max(pump.unwrap_or(0.0)),
        zero_rpm: zero && pump.is_none(),
        stop_below: stop.max(gpu.unwrap_or(0.)),
    };
    Ok((fan, label, FanMode::Curve(curve)))
}
pub fn preview(json: &Value, s: &Snapshot) -> Res<Preview> {
    let fc = &json["FanControl"];
    let rows = fc["Controls"].as_array().filter(|a| !a.is_empty() && a.len() <= 128).ok_or("This isn't a Fan Control profile")?;
    if ["FanCurves", "CustomSensors"].iter().any(|&k| fc[k].as_array().is_some_and(|v| v.len() > 512)) {
        return Err("Too many entries".into());
    }
    let mut out = Preview::default();
    for c in rows {
        if c["Enable"].as_bool() != Some(true) {
            continue;
        }
        let nick = c["NickName"].as_str().or_else(|| c["Identifier"].as_str()).unwrap_or("Control");
        match convert(fc, c, s) {
            Ok((fan, label, mode)) => {
                let detail = match &mode {
                    FanMode::Curve(g) => format!(
                        "Smart curve · {} points · {}",
                        g.points.len(),
                        g.source.sensors.iter().filter_map(|id| s.sensor(id)).map(|t| t.name.as_str()).collect::<Vec<_>>().join(" + ")
                    ),
                    FanMode::Fixed { duty } => format!("Fixed {duty}%"),
                    FanMode::Bios => "Automatic".to_owned(),
                };
                if out.modes.insert(fan, mode).is_some() {
                    return Err("Two controls point at the same header".into());
                }
                out.summary.push(format!("{nick} → {label} · {detail}"))
            }
            Err(e) => out.skipped.push(format!("{nick} · {e}")),
        }
    }
    Ok(out)
}

pub fn merge(cfg: &mut Config, preview: &Preview, name: &str, replace: bool, activate: bool) -> Res<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) || ["Auto", "Max"].iter().any(|x| name.eq_ignore_ascii_case(x)) {
        return Err("Choose a different profile name".into());
    }
    if preview.modes.is_empty() {
        return Err("Nothing to import".into());
    }
    let mut profile = match (replace, cfg.profile(name)) {
        (true, Some(old)) => old.clone(),
        (true, None) => return Err("Profile no longer exists".into()),
        (false, Some(_)) => return Err("Name already in use".into()),
        (false, None) => Profile { name: name.into(), fans: cfg.fans.keys().map(|id| (id.clone(), FanMode::Bios)).collect() },
    };
    profile.fans.extend(preview.modes.clone());
    if activate {
        cfg.settings.pinned_profile = Some(profile.name.clone())
    }
    if replace {
        *cfg.profile_mut(name).unwrap() = profile
    } else {
        cfg.profiles.push(profile)
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{FanView, SensorView};
    use serde_json::json;
    fn board() -> Snapshot {
        let mut s = Snapshot { chip: Some("Nuvoton NCT6701D @ 0x290".into()), ..Default::default() };
        for (i, h) in ["CHA_FAN1", "CPU_FAN", "CHA_FAN2", "CHA_FAN3", "CPU_OPT", "CHA_FAN4", "AIO_PUMP"].iter().enumerate() {
            s.fans.push(FanView {
                id: format!("fan{}", i + 1),
                header: h.to_string(),
                controllable: i != 4,
                pump_floor: (i == 6).then_some(40.),
                ..Default::default()
            });
        }
        for id in ["mb.vrm", "mb.systin", "mb.cpu_package", "gpu", "dimm51", "dimm53", "nvme.a", "nvme.b"] {
            s.sensors.push(SensorView { id: id.into(), name: id.into(), ..Default::default() });
        }
        s
    }
    #[test]
    fn mix_requires_all_sensors_and_preserves_unmatched_modes() {
        let mut s = board();
        let fc = json!({"FanControl":{
            "Controls":[
                {"Identifier":"/lpc/nct6701d/control/0","Enable":true,"SelectedFanCurve":{"Name":"mix"}},
                {"Identifier":"/lpc/nct6701d/control/6","Enable":true,"ManualControl":true,"ManualControlValue":80},
                {"Identifier":"NVApiWrapper/0-model/control/2","Enable":true,"SelectedStop":6,"SelectedFanCurve":{"Name":"GPU"}}
            ],
            "FanCurves":[
                {"Name":"mix","CommandMode":0,"Points":["40,20","80,90"],"SelectedTempSource":{"Identifier":"Mix/case"}},
                {"Name":"GPU","CommandMode":0,"Points":["25,0","30,30","90,100"],"SelectedTempSource":{"Identifier":"NVApiWrapper/0-model/sensor/0"}}
            ],
            "CustomSensors":[{"Identifier":"Mix/case","SelectedMixFunction":1,"SelectedSensors":[
                {"Identifier":"/memory/dimm/1/temperature/0"},{"Identifier":"/memory/dimm/3/temperature/0"},
                {"Identifier":"/lpc/nct6701d/temperature/1"},{"Identifier":"/lpc/nct6701d/temperature/2"},
                {"Identifier":"/nvme/0/temperature/0"},{"Identifier":"/nvme/1/temperature/0"}]}]
        }});
        let p = preview(&fc, &s).unwrap();
        assert_eq!(p.modes.len(), 2);
        assert_eq!(p.skipped.len(), 1);
        assert!(matches!(&p.modes["fan1"],FanMode::Curve(c) if c.source.sensors.len()==6));
        assert!(!p.modes.contains_key("gpu.fan3"));
        let mut cfg = Config::default();
        cfg.adopt_fan("fan2", true, true);
        let old = cfg.profiles.clone();
        merge(&mut cfg, &p, "Imported", false, true).unwrap();
        assert_eq!(cfg.settings.pinned_profile.as_deref(), Some("Imported"));
        assert_eq!(&cfg.profiles[..old.len()], old.as_slice());
        assert!(merge(&mut cfg, &p, "Imported", false, true).is_err());
        assert!(merge(&mut cfg, &p, "Max", true, true).is_err());
        merge(&mut cfg, &p, "Balanced", true, false).unwrap();
        assert_eq!(cfg.profile("Balanced").unwrap().fans["fan2"], old[1].fans["fan2"]);
        assert_eq!(cfg.settings.pinned_profile.as_deref(), Some("Imported"));
        s.sensors.pop();
        assert_eq!(preview(&fc, &s).unwrap().skipped.len(), 2);
    }
    #[test]
    fn import_preserves_pinned_profile_and_curve_after_reload() {
        let s = board();
        let data = json!({"FanControl":{
            "Controls":[{"Identifier":"/lpc/nct6701d/control/1","Enable":true,"SelectedFanCurve":{"Name":"CPU"}}],
            "FanCurves":[{"Name":"CPU","CommandMode":0,"Points":["40,25","90,100"],
                "SelectedTempSource":{"Identifier":"/lpc/nct6701d/temperature/26"}}]
        }});
        let p = preview(&data, &s).unwrap();
        assert_eq!(p.modes.len(), 1);
        assert!(p.skipped.is_empty());
        for (dest, replace) in [("Balanced", true), ("Imported", false)] {
            let mut cfg = Config::default();
            merge(&mut cfg, &p, dest, replace, true).unwrap();
            cfg.adopt_fan("fan2", true, true);
            let saved = serde_json::to_vec(&cfg).unwrap();
            let loaded: Config = serde_json::from_slice(&saved).unwrap();
            assert_eq!(loaded.settings.pinned_profile.as_deref(), Some(dest));
            assert_eq!(loaded.profile(dest).unwrap().fans["fan2"], p.modes["fan2"]);
        }
    }

    #[test]
    fn unsafe_and_invalid_rows_cannot_overwrite_a_profile() {
        let s = board();
        let fc = json!({"FanControl":{"Controls":[
            {"Identifier":"/lpc/nct6701d/control/6","Enable":true,"ManualControl":true,"ManualControlValue":0},
            {"Identifier":"/lpc/nct6701d/control/4","Enable":true,"ManualControl":true,"ManualControlValue":50},
            {"Identifier":"NVApiWrapper/0-test/control/1","Enable":true,"ManualControl":true,"ManualControlValue":5}
        ]}});
        let p = preview(&fc, &s).unwrap();
        assert_eq!(p.skipped.len(), 3);
        let mut cfg = Config::default();
        let copy = cfg.clone();
        assert!(merge(&mut cfg, &p, "Balanced", true, true).is_err());
        assert_eq!(cfg, copy);
        assert!(preview(&json!({}), &s).is_err());
    }

    #[test]
    fn other_controllers_and_newer_identifiers_map_too() {
        let mut s = Snapshot { chip: Some("ITE IT8688E @ 0xa40 + ITE IT8792E @ 0xa60".into()), ..Default::default() };
        for i in 1..=8 {
            s.fans.push(FanView { id: format!("fan{i}"), header: format!("Fan {i}"), controllable: true, ..Default::default() });
        }
        for id in ["cpu", "mb.temp3"] {
            s.sensors.push(SensorView { id: id.into(), name: id.into(), ..Default::default() });
        }
        let curve = |name: &str, src: &str| json!({"Name": name, "CommandMode": 0, "Points": ["40,25", "90,100"], "SelectedTempSource": {"Identifier": src}});
        let ctl = |id: &str, c: &str| json!({"Identifier": id, "Enable": true, "SelectedFanCurve": {"Name": c}});
        let p = preview(
            &json!({"FanControl": {
                "Controls": [
                    ctl("/lpc/it8688e/0/control/0", "cpu"), ctl("/lpc/it8688e/control/2", "board"),
                    ctl("/lpc/it8792e/1/control/0", "cpu"), ctl("/lpc/nct6798d/control/1", "cpu")
                ],
                "FanCurves": [curve("cpu", "/amdcpu/0/temperature/2"), curve("board", "/lpc/it8688e/0/temperature/2")]
            }}),
            &s,
        )
        .unwrap();
        let src = |id: &str| matches!(&p.modes[id], FanMode::Curve(c) if c.source.sensors == [if id == "fan1" { "cpu" } else { "mb.temp3" }]);
        assert_eq!(p.modes.len(), 2);
        assert!(src("fan1") && src("fan3"));
        // The second controller's fans are numbered after the first one's: never guessed.
        assert_eq!(p.skipped.len(), 2);
    }
}
