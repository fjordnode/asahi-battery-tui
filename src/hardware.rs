use std::{
    fs,
    path::{Path, PathBuf},
};

const POWER_SUPPLY_BASE: &str = "/sys/class/power_supply";

pub struct Battery {
    pub charge_full_uah: i64,
    pub capacity: f64,
    pub status: String,
    pub power_w: f64,
    pub charging: bool,
    pub voltage_v: f64,
    pub current_a: f64,
    pub temp_c: f64,
    pub health: String,
    pub cycle_count: u32,
    pub energy_now_wh: f64,
    pub energy_full_wh: f64,
    pub energy_design_wh: f64,
    pub time_to_empty_s: u64,
    pub time_to_full_s: u64,
    pub model: String,
    pub mfg_date: String,
}

pub struct Charger {
    pub ac_online: bool,
    pub power_limit_w: f64,
    pub ports: Vec<UsbPort>,
}

pub struct UsbPort {
    pub index: u8,
    pub online: bool,
    pub usb_type: String,
}

pub struct TempSensor {
    pub label: String,
    pub path: PathBuf,
}

pub struct PowerSourcePaths {
    pub battery: Option<PathBuf>,
    pub ac: Option<PathBuf>,
    pub ports: Vec<PathBuf>,
}

// ── sysfs helpers ───────────────────────────────────────────────────────────

fn read_sysfs_path_str(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn read_sysfs_path(path: &Path) -> i64 {
    read_sysfs_path_str(path).parse().unwrap_or(0)
}

fn read_attr_str(base: &Path, name: &str) -> String {
    read_sysfs_path_str(&base.join(name))
}

fn read_attr_i64(base: &Path, name: &str) -> i64 {
    read_sysfs_path(&base.join(name))
}

fn non_negative(v: i64) -> u64 {
    v.max(0) as u64
}

fn micro_pair_to_base(a: i64, b: i64) -> f64 {
    (a.unsigned_abs() as f64 * b.unsigned_abs() as f64) / 1_000_000_000_000.0
}

pub fn discover_power_sources() -> PowerSourcePaths {
    discover_at(Path::new(POWER_SUPPLY_BASE))
}

fn discover_at(base: &Path) -> PowerSourcePaths {
    let mut system_found = false;
    let mut sources = PowerSourcePaths {
        battery: None,
        ac: None,
        ports: Vec::new(),
    };

    let Ok(entries) = fs::read_dir(base) else {
        return sources;
    };
    let mut dirs: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    dirs.sort_by_key(|e| e.file_name());

    for entry in dirs {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let supply_type = read_sysfs_path_str(&path.join("type"));
        if supply_type == "Battery" {
            let present_path = path.join("present");
            let is_present = !present_path.exists() || read_sysfs_path(&present_path) == 1;
            let scope = read_attr_str(&path, "scope");
            if !is_present || scope == "Device" {
                continue;
            }
            if sources.battery.is_none() || (!system_found && scope == "System") {
                system_found = scope == "System";
                sources.battery = Some(path);
            }
            continue;
        }
        if supply_type == "Mains" {
            if sources.ac.is_none() {
                sources.ac = Some(path.clone());
            }
            continue;
        }

        let has_online = path.join("online").exists();
        let has_usb_type = path.join("usb_type").exists();
        if has_usb_type || supply_type.starts_with("USB") {
            sources.ports.push(path.clone());
            continue;
        }
        if sources.ac.is_none() && has_online && path.join("input_power_limit").exists() {
            sources.ac = Some(path.clone());
        }
    }

    if let Some(ref ac_path) = sources.ac {
        sources.ports.retain(|p| p != ac_path);
    }
    sources
}

// ── data readers ────────────────────────────────────────────────────────────

pub fn read_charge_counter(path: &Path) -> Option<i64> {
    read_attr_str(path, "charge_counter").parse().ok()
}

pub fn read_battery(battery_path: &Path, reference_uv: &mut Option<i64>) -> Option<Battery> {
    if !battery_path.exists() {
        return None;
    }
    let present_path = battery_path.join("present");
    if present_path.exists() && read_sysfs_path(&present_path) == 0 {
        return None;
    }

    let power_raw = read_attr_i64(battery_path, "power_now");
    let current_raw = read_attr_i64(battery_path, "current_now");
    let voltage_raw = read_attr_i64(battery_path, "voltage_now");
    let status = read_attr_str(battery_path, "status");
    let charging = status == "Charging" || status == "Full";
    let mfg_y = read_attr_str(battery_path, "manufacture_year");
    let mfg_m: u32 = read_attr_str(battery_path, "manufacture_month")
        .parse()
        .unwrap_or(0);
    let mfg_d: u32 = read_attr_str(battery_path, "manufacture_day")
        .parse()
        .unwrap_or(0);

    let charge_now_raw = read_attr_i64(battery_path, "charge_now");
    let charge_full_raw = read_attr_i64(battery_path, "charge_full");
    let charge_design_raw = read_attr_i64(battery_path, "charge_full_design");
    let energy_now_raw = read_attr_i64(battery_path, "energy_now");
    let energy_full_raw = read_attr_i64(battery_path, "energy_full");
    let energy_design_raw = read_attr_i64(battery_path, "energy_full_design");

    // Keep one conversion voltage for this battery across load changes and suspend.
    if reference_uv.is_none() {
        // Minimum design voltage may be a cutoff, not the nominal voltage.
        let nominal_uv = |energy: i64, charge: i64| {
            if energy > 0 && charge > 0 {
                (energy as f64 * 1_000_000.0 / charge as f64).round() as i64
            } else {
                0
            }
        };
        *reference_uv = [
            nominal_uv(energy_design_raw, charge_design_raw),
            nominal_uv(energy_full_raw, charge_full_raw),
            voltage_raw,
            read_attr_i64(battery_path, "voltage_min_design"),
        ]
        .into_iter()
        .find(|v| *v > 0);
    }
    let energy_wh = |energy: i64, charge: i64| {
        if energy > 0 {
            energy as f64 / 1_000_000.0
        } else {
            micro_pair_to_base(charge.max(0), reference_uv.unwrap_or(0))
        }
    };
    let energy_now_wh = energy_wh(energy_now_raw, charge_now_raw);
    let energy_full_wh = energy_wh(energy_full_raw, charge_full_raw);
    let energy_design_wh = energy_wh(energy_design_raw, charge_design_raw);

    let capacity = if energy_full_wh > 0.0 {
        (energy_now_wh / energy_full_wh * 100.0).clamp(0.0, 100.0)
    } else if charge_full_raw > 0 {
        (charge_now_raw.unsigned_abs() as f64 / charge_full_raw.unsigned_abs() as f64 * 100.0)
            .clamp(0.0, 100.0)
    } else {
        read_attr_str(battery_path, "capacity")
            .parse()
            .unwrap_or(0.0)
    };

    let power_w = if power_raw != 0 {
        power_raw.unsigned_abs() as f64 / 1_000_000.0
    } else if current_raw != 0 && voltage_raw > 0 {
        micro_pair_to_base(current_raw, voltage_raw)
    } else {
        0.0
    };

    let temp_raw = read_attr_i64(battery_path, "temp");
    let temp_c = if temp_raw == 0 {
        0.0
    } else if temp_raw.unsigned_abs() >= 1000 {
        temp_raw as f64 / 1000.0
    } else {
        temp_raw as f64 / 10.0
    };

    let health = {
        let raw = read_attr_str(battery_path, "health");
        if raw.is_empty() {
            "Unknown".to_string()
        } else {
            raw
        }
    };
    let model = {
        let raw = read_attr_str(battery_path, "model_name");
        if !raw.is_empty() {
            raw
        } else {
            let manufacturer = read_attr_str(battery_path, "manufacturer");
            let serial = read_attr_str(battery_path, "serial_number");
            if manufacturer.is_empty() && serial.is_empty() {
                "N/A".to_string()
            } else if serial.is_empty() {
                manufacturer
            } else if manufacturer.is_empty() {
                serial
            } else {
                format!("{manufacturer} {serial}")
            }
        }
    };
    let mfg_date = if !mfg_y.is_empty() && mfg_m > 0 && mfg_d > 0 {
        format!("{mfg_y}-{mfg_m:02}-{mfg_d:02}")
    } else {
        "N/A".to_string()
    };

    Some(Battery {
        charge_full_uah: charge_full_raw,
        capacity,
        status: if status.is_empty() {
            "Unknown".to_string()
        } else {
            status
        },
        charging,
        power_w,
        voltage_v: voltage_raw as f64 / 1_000_000.0,
        current_a: current_raw.unsigned_abs() as f64 / 1_000_000.0,
        temp_c,
        health,
        cycle_count: non_negative(read_attr_i64(battery_path, "cycle_count")) as u32,
        energy_now_wh,
        energy_full_wh,
        energy_design_wh,
        time_to_empty_s: non_negative(read_attr_i64(battery_path, "time_to_empty_now")),
        time_to_full_s: non_negative(read_attr_i64(battery_path, "time_to_full_now")),
        model,
        mfg_date,
    })
}

/// Fast read of instantaneous battery discharge power (only returns `Some` when
/// actively discharging from the battery, ignoring AC charging or charge-inhibited states).
pub fn read_battery_discharging_w(battery_path: &Path) -> Option<f64> {
    if read_attr_str(battery_path, "status") != "Discharging" {
        return None;
    }
    let power_raw = read_attr_i64(battery_path, "power_now");
    let power_w = if power_raw != 0 {
        power_raw.unsigned_abs() as f64 / 1_000_000.0
    } else {
        let current_raw = read_attr_i64(battery_path, "current_now");
        let voltage_raw = read_attr_i64(battery_path, "voltage_now");
        if current_raw != 0 && voltage_raw > 0 {
            micro_pair_to_base(current_raw, voltage_raw)
        } else {
            0.0
        }
    };
    (power_w > 0.0).then_some(power_w)
}

pub fn read_charger(ac_path: Option<&Path>, port_paths: &[PathBuf]) -> Option<Charger> {
    let mut ports = Vec::new();
    for (i, p) in port_paths.iter().enumerate() {
        let online = read_attr_i64(p, "online") == 1;
        let raw = read_attr_str(p, "usb_type");
        let fallback = read_attr_str(p, "type");
        let source_type = if raw.is_empty() { fallback } else { raw };
        let usb_type = active_usb_type(&source_type).to_owned();
        ports.push(UsbPort {
            index: (i + 1) as u8,
            online,
            usb_type: if usb_type.is_empty() {
                "Unknown".to_string()
            } else {
                usb_type
            },
        });
    }

    let (ac_online, power_limit_w) = if let Some(ac) = ac_path {
        let online = read_attr_i64(ac, "online") == 1;
        let mut limit = read_attr_i64(ac, "input_power_limit") as f64 / 1_000_000.0;
        if limit <= 0.0 {
            let current_max = read_attr_i64(ac, "current_max");
            let voltage_max = read_attr_i64(ac, "voltage_max");
            if current_max > 0 && voltage_max > 0 {
                limit = micro_pair_to_base(current_max, voltage_max);
            }
        }
        (online, limit)
    } else {
        (ports.iter().any(|p| p.online), 0.0)
    };

    if ac_path.is_none() && ports.is_empty() {
        return None;
    }

    Some(Charger {
        ac_online,
        power_limit_w,
        ports,
    })
}

pub fn discover_temp_sensors() -> Vec<TempSensor> {
    let mut sensors = Vec::new();
    let base = Path::new("/sys/class/hwmon");
    let Ok(entries) = fs::read_dir(base) else {
        return sensors;
    };
    let mut dirs: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    dirs.sort_by_key(|e| e.file_name());
    for entry in dirs {
        let hwmon = entry.path();
        let name = fs::read_to_string(hwmon.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let Ok(files) = fs::read_dir(&hwmon) else {
            continue;
        };
        let mut temp_files: Vec<_> = files.filter_map(|f| f.ok()).collect();
        temp_files.sort_by_key(|f| f.file_name());
        for f in temp_files {
            let fname = f.file_name().to_string_lossy().to_string();
            if fname.starts_with("temp") && fname.ends_with("_input") {
                let label_name = fname.replace("_input", "_label");
                let label = fs::read_to_string(hwmon.join(&label_name))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| name.clone());
                // Skip battery temp (already shown in Battery box)
                if name == "macsmc_battery" {
                    continue;
                }
                if let Ok(val) = fs::read_to_string(f.path()) {
                    if let Ok(v) = val.trim().parse::<i64>() {
                        if v < -40000 {
                            continue;
                        }
                    }
                }
                sensors.push(TempSensor {
                    label,
                    path: f.path(),
                });
            }
        }
    }
    sensors
}

pub fn read_temps(sensors: &[TempSensor]) -> Vec<(String, f64)> {
    sensors
        .iter()
        .filter_map(|s| {
            let val = read_sysfs_path(&s.path) as f64 / 1000.0;
            if !(-40.0..=150.0).contains(&val) {
                None
            } else {
                Some((s.label.clone(), val))
            }
        })
        .collect()
}

fn active_usb_type(types: &str) -> &str {
    types
        .split_once('[')
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(active, _)| active.trim())
        .unwrap_or(types.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_present_system_battery_and_ignores_accessories() {
        let root = std::env::temp_dir().join(format!("battery-selection-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (name, scope, present) in [
            ("A", "Unknown", "1"),
            ("B", "System", "0"),
            ("C", "System", "1"),
            ("D", "Device", "1"),
        ] {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("type"), "Battery").unwrap();
            fs::write(path.join("scope"), scope).unwrap();
            fs::write(path.join("present"), present).unwrap();
        }
        assert_eq!(discover_at(&root).battery, Some(root.join("C")));
        fs::remove_dir_all(root.join("C")).unwrap();
        assert_eq!(discover_at(&root).battery, Some(root.join("A")));
        fs::remove_dir_all(root.join("A")).unwrap();
        assert!(discover_at(&root).battery.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn voltage_change_alone_does_not_change_energy() {
        let root = std::env::temp_dir().join(format!("battery-charge-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("charge_now"), "4000000").unwrap();
        fs::write(root.join("charge_full"), "5000000").unwrap();
        fs::write(root.join("voltage_now"), "12000000").unwrap();
        let mut reference = None;
        let before = read_battery(&root, &mut reference).unwrap();
        fs::write(root.join("voltage_now"), "11800000").unwrap();
        let after = read_battery(&root, &mut reference).unwrap();
        assert_eq!(before.energy_now_wh, 48.0);
        assert_eq!(after.energy_now_wh, before.energy_now_wh);
        assert_eq!(after.voltage_v, 11.8);
        fs::write(root.join("energy_now"), "42000000").unwrap();
        assert_eq!(
            read_battery(&root, &mut reference).unwrap().energy_now_wh,
            42.0
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn selects_active_usb_type() {
        assert_eq!(active_usb_type("C [PD]"), "PD");
        assert_eq!(active_usb_type("[C] PD"), "C");
        assert_eq!(active_usb_type("SDP [DCP] C"), "DCP");
        assert_eq!(active_usb_type("USB"), "USB");
    }
}
