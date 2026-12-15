use std::fs;
use std::io::{BufRead, Write};
use std::path::PathBuf;

#[derive(Clone)]
pub struct SleepEvent {
    pub wake_time: u64,
    pub duration_s: u64,
    pub cap_before: f64,
    pub cap_after: f64,
    pub energy_before_wh: f64,
    pub energy_after_wh: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SleepDirection {
    Charging,
    Discharging,
    Flat,
}

const NET_WH_EPS: f64 = 0.05;
const NET_PCT_EPS: f64 = 0.2;

impl SleepEvent {
    pub fn net_pct(&self) -> f64 {
        self.cap_after - self.cap_before
    }

    pub fn net_pct_per_hour(&self) -> f64 {
        if self.duration_s == 0 {
            return 0.0;
        }
        let hours = self.duration_s as f64 / 3600.0;
        self.net_pct() / hours
    }

    pub fn net_wh(&self) -> f64 {
        self.energy_after_wh - self.energy_before_wh
    }

    pub fn avg_net_power_w(&self) -> f64 {
        if self.duration_s == 0 {
            return 0.0;
        }
        let hours = self.duration_s as f64 / 3600.0;
        self.net_wh() / hours
    }

    pub fn direction(&self) -> SleepDirection {
        let net_wh = self.net_wh();
        let net_pct = self.net_pct();
        if net_wh > NET_WH_EPS || net_pct > NET_PCT_EPS {
            SleepDirection::Charging
        } else if net_wh < -NET_WH_EPS || net_pct < -NET_PCT_EPS {
            SleepDirection::Discharging
        } else {
            SleepDirection::Flat
        }
    }

    pub fn drain_pct(&self) -> f64 {
        -self.net_pct()
    }

    pub fn drain_pct_per_hour(&self) -> f64 {
        -self.net_pct_per_hour()
    }

    pub fn drain_wh(&self) -> f64 {
        -self.net_wh()
    }

    pub fn avg_power_w(&self) -> f64 {
        -self.avg_net_power_w()
    }

    pub fn duration_str(&self) -> String {
        let h = self.duration_s / 3600;
        let m = (self.duration_s % 3600) / 60;
        format!("{h}h {m:02}m")
    }

    pub fn time_str(&self) -> String {
        let tm = safe_localtime(self.wake_time);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    }

    pub fn to_csv(&self) -> String {
        format!(
            "{},{},{:.2},{:.2},{:.3},{:.3}",
            self.wake_time,
            self.duration_s,
            self.cap_before,
            self.cap_after,
            self.energy_before_wh,
            self.energy_after_wh
        )
    }

    pub fn from_csv(line: &str) -> Option<Self> {
        let p: Vec<&str> = line.trim().split(',').collect();
        if p.len() < 6 {
            return None;
        }
        Some(Self {
            wake_time: p[0].parse().ok()?,
            duration_s: p[1].parse().ok()?,
            cap_before: p[2].parse().ok()?,
            cap_after: p[3].parse().ok()?,
            energy_before_wh: p[4].parse().ok()?,
            energy_after_wh: p[5].parse().ok()?,
        })
    }
}

fn sleep_log_path() -> PathBuf {
    let dir = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
        .join(".local/share/asahi-battery-tui");
    let _ = fs::create_dir_all(&dir);
    dir.join("sleep_log.csv")
}

pub fn load_sleep_log() -> Vec<SleepEvent> {
    let path = sleep_log_path();
    let Ok(file) = fs::File::open(&path) else {
        return Vec::new();
    };
    std::io::BufReader::new(file)
        .lines()
        .filter_map(|l| l.ok().and_then(|s| SleepEvent::from_csv(&s)))
        .collect()
}

pub fn append_sleep_event(event: &SleepEvent) {
    let path = sleep_log_path();
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}", event.to_csv());
    }
}

pub fn prune_sleep_log(max_age_secs: u64) {
    let path = sleep_log_path();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cutoff = now.saturating_sub(max_age_secs);

    if let Err(error) = crate::logs::prune(&path, cutoff) {
        eprintln!("Could not prune {}: {error}", path.display());
    }
}

/// Minimum suspended seconds to record.
pub const SLEEP_DETECT_THRESHOLD_S: u64 = 30;

/// Safe wrapper around libc::localtime with null-pointer check.
pub fn safe_localtime(epoch: u64) -> libc::tm {
    let t = epoch as libc::time_t;
    let ptr = unsafe { libc::localtime(&t) };
    if ptr.is_null() {
        // Return a zeroed tm struct as fallback
        unsafe { std::mem::zeroed() }
    } else {
        unsafe { *ptr }
    }
}

// CLOCK_BOOTTIME includes suspended time, CLOCK_MONOTONIC excludes it.
// Neither clock follows wall-clock corrections.
pub fn suspended_time() -> Option<std::time::Duration> {
    fn read(id: libc::clockid_t) -> Option<std::time::Duration> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is writable and lives through the call.
        if unsafe { libc::clock_gettime(id, &mut ts) } != 0 {
            return None;
        }
        Some(std::time::Duration::new(
            ts.tv_sec.try_into().ok()?,
            ts.tv_nsec.try_into().ok()?,
        ))
    }
    let awake = read(libc::CLOCK_MONOTONIC)?;
    Some(read(libc::CLOCK_BOOTTIME)?.saturating_sub(awake))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn sleep_event_math_handles_zero_duration() {
        let ev = SleepEvent {
            wake_time: 0,
            duration_s: 0,
            cap_before: 75.0,
            cap_after: 74.0,
            energy_before_wh: 38.0,
            energy_after_wh: 37.8,
        };
        assert!(approx_eq(ev.drain_pct(), 1.0, 1e-6));
        assert!(approx_eq(ev.drain_wh(), 0.2, 1e-6));
        assert!(approx_eq(ev.drain_pct_per_hour(), 0.0, 1e-6));
        assert!(approx_eq(ev.avg_power_w(), 0.0, 1e-6));
        assert!(approx_eq(ev.net_pct(), -1.0, 1e-6));
        assert!(approx_eq(ev.net_wh(), -0.2, 1e-6));
        assert!(approx_eq(ev.net_pct_per_hour(), 0.0, 1e-6));
        assert!(approx_eq(ev.avg_net_power_w(), 0.0, 1e-6));
        assert!(ev.direction() == SleepDirection::Discharging);
    }

    #[test]
    fn sleep_event_math_for_nonzero_duration() {
        let ev = SleepEvent {
            wake_time: 0,
            duration_s: 7200,
            cap_before: 90.0,
            cap_after: 88.0,
            energy_before_wh: 44.0,
            energy_after_wh: 43.0,
        };
        assert!(approx_eq(ev.drain_pct(), 2.0, 1e-6));
        assert!(approx_eq(ev.drain_pct_per_hour(), 1.0, 1e-6));
        assert!(approx_eq(ev.drain_wh(), 1.0, 1e-6));
        assert!(approx_eq(ev.avg_power_w(), 0.5, 1e-6));
        assert!(approx_eq(ev.net_pct(), -2.0, 1e-6));
        assert!(approx_eq(ev.net_pct_per_hour(), -1.0, 1e-6));
        assert!(approx_eq(ev.net_wh(), -1.0, 1e-6));
        assert!(approx_eq(ev.avg_net_power_w(), -0.5, 1e-6));
        assert!(ev.direction() == SleepDirection::Discharging);
        assert_eq!(ev.duration_str(), "2h 00m");
    }

    #[test]
    fn sleep_event_direction_detects_charging() {
        let ev = SleepEvent {
            wake_time: 0,
            duration_s: 3600,
            cap_before: 55.0,
            cap_after: 56.0,
            energy_before_wh: 20.0,
            energy_after_wh: 20.8,
        };
        assert!(approx_eq(ev.net_pct(), 1.0, 1e-6));
        assert!(approx_eq(ev.net_pct_per_hour(), 1.0, 1e-6));
        assert!(approx_eq(ev.net_wh(), 0.8, 1e-6));
        assert!(approx_eq(ev.avg_net_power_w(), 0.8, 1e-6));
        assert!(ev.direction() == SleepDirection::Charging);
    }

    #[test]
    fn sleep_event_direction_detects_flat() {
        let ev = SleepEvent {
            wake_time: 0,
            duration_s: 7200,
            cap_before: 70.0,
            cap_after: 70.1,
            energy_before_wh: 30.0,
            energy_after_wh: 30.02,
        };
        assert!(ev.direction() == SleepDirection::Flat);
    }

    #[test]
    fn sleep_event_csv_roundtrip() {
        let ev = SleepEvent {
            wake_time: 1_700_000_000,
            duration_s: 1800,
            cap_before: 65.5,
            cap_after: 64.9,
            energy_before_wh: 32.125,
            energy_after_wh: 31.812,
        };
        let line = ev.to_csv();
        let parsed = SleepEvent::from_csv(&line).expect("event should parse");

        assert_eq!(parsed.wake_time, ev.wake_time);
        assert_eq!(parsed.duration_s, ev.duration_s);
        assert!(approx_eq(parsed.cap_before, ev.cap_before, 1e-6));
        assert!(approx_eq(parsed.cap_after, ev.cap_after, 1e-6));
        assert!(approx_eq(
            parsed.energy_before_wh,
            ev.energy_before_wh,
            1e-6
        ));
        assert!(approx_eq(parsed.energy_after_wh, ev.energy_after_wh, 1e-6));
    }
}
