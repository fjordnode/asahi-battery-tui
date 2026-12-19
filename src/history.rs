use std::fs;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use crate::sleep::{safe_localtime, SleepEvent};

// ── Data types ──────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct HistorySample {
    pub timestamp: u64,
    pub capacity: f64,
    pub power_w: f64,
    pub temp_c: f64,
    pub voltage_v: f64,
    pub ac_online: Option<bool>,
}

impl HistorySample {
    pub fn to_csv(&self) -> String {
        format!(
            "{},{:.2},{:.2},{:.1},{:.2},{}",
            self.timestamp,
            self.capacity,
            self.power_w,
            self.temp_c,
            self.voltage_v,
            self.ac_online.map(|v| if v { 1 } else { 0 }).unwrap_or(2)
        )
    }

    pub fn from_csv(line: &str) -> Option<Self> {
        let p: Vec<&str> = line.trim().split(',').collect();
        if p.len() < 5 {
            return None;
        }
        Some(Self {
            timestamp: p[0].parse().ok()?,
            capacity: p[1].parse::<f64>().ok()?.clamp(0.0, 100.0),
            power_w: p[2].parse().ok()?,
            temp_c: p[3].parse().ok()?,
            voltage_v: p[4].parse().ok()?,
            ac_online: p.get(5).and_then(|v| match *v {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            }),
        })
    }
}

// ── Timeframe ───────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Timeframe {
    Live,
    Hour1,
    Hour6,
    Hour12,
    Hour24,
}

impl Timeframe {
    pub fn next(self) -> Self {
        match self {
            Self::Live => Self::Hour1,
            Self::Hour1 => Self::Hour6,
            Self::Hour6 => Self::Hour12,
            Self::Hour12 => Self::Hour24,
            Self::Hour24 => Self::Live,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Live => "Live",
            Self::Hour1 => "1h",
            Self::Hour6 => "6h",
            Self::Hour12 => "12h",
            Self::Hour24 => "24h",
        }
    }

    pub fn duration_secs(self) -> u64 {
        match self {
            Self::Live => 0,
            Self::Hour1 => 3600,
            Self::Hour6 => 6 * 3600,
            Self::Hour12 => 12 * 3600,
            Self::Hour24 => 24 * 3600,
        }
    }
}

// ── File I/O ────────────────────────────────────────────────────────────────

fn history_path() -> PathBuf {
    let dir = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
        .join(".local/share/asahi-battery-tui");
    let _ = fs::create_dir_all(&dir);
    dir.join("history.csv")
}

pub fn append_sample(sample: &HistorySample) {
    let path = history_path();
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}", sample.to_csv());
    }
}

pub fn load_history() -> Vec<HistorySample> {
    let path = history_path();
    let Ok(file) = fs::File::open(&path) else {
        return Vec::new();
    };
    std::io::BufReader::new(file)
        .lines()
        .filter_map(|l| l.ok().and_then(|s| HistorySample::from_csv(&s)))
        .collect()
}

pub fn prune_history(max_age_secs: u64) {
    let path = history_path();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let cutoff = now.saturating_sub(max_age_secs);

    if let Err(error) = crate::logs::prune(&path, cutoff) {
        eprintln!("Could not prune {}: {error}", path.display());
    }
}

// ── Timeframe query ─────────────────────────────────────────────────────────

#[allow(dead_code)]
pub struct TimeframeData {
    pub timestamps: Vec<u64>,
    pub capacity: Vec<f64>,
    pub power: Vec<f64>,
    pub temp: Vec<f64>,
    pub voltage: Vec<f64>,
    pub ac_state: Vec<Option<bool>>,
}

pub fn query_timeframe_at(
    history: &[HistorySample],
    timeframe: Timeframe,
    num_buckets: usize,
    sleep_log: &[SleepEvent],
    anchor_now: u64,
) -> TimeframeData {
    let nan_vec = vec![f64::NAN; num_buckets];
    let empty = TimeframeData {
        timestamps: (0..num_buckets).map(|_| 0).collect(),
        capacity: nan_vec.clone(),
        power: nan_vec.clone(),
        temp: nan_vec.clone(),
        voltage: nan_vec,
        ac_state: vec![None; num_buckets],
    };

    if num_buckets == 0 || timeframe == Timeframe::Live {
        return empty;
    }

    let window = timeframe.duration_secs();
    let start = anchor_now.saturating_sub(window);
    let bucket_duration = window as f64 / num_buckets as f64;

    #[derive(Default, Clone)]
    struct Bucket {
        capacity: f64,
        temp: f64,
        voltage: f64,
        count: usize,
        peak: Option<(f64, u64, Option<bool>)>,
    }
    let mut buckets = vec![Bucket::default(); num_buckets];
    for sample in history {
        if !(start..=anchor_now).contains(&sample.timestamp) {
            continue;
        }
        // Include the anchor itself in the final bucket.
        let index =
            ((sample.timestamp - start) as u128 * num_buckets as u128 / window as u128) as usize;
        let b = &mut buckets[index.min(num_buckets - 1)];
        b.capacity += sample.capacity;
        b.temp += sample.temp_c;
        b.voltage += sample.voltage_v;
        b.count += 1;
        if b.peak.is_none_or(|(power, ts, _)| {
            !power.is_finite()
                || sample.power_w > power
                || (sample.power_w == power && sample.timestamp >= ts)
        }) {
            b.peak = Some((sample.power_w, sample.timestamp, sample.ac_online));
        }
    }

    let mut timestamps = Vec::with_capacity(num_buckets);
    let mut capacity = Vec::with_capacity(num_buckets);
    let mut power = Vec::with_capacity(num_buckets);
    let mut temp = Vec::with_capacity(num_buckets);
    let mut voltage = Vec::with_capacity(num_buckets);
    let mut ac_state = Vec::with_capacity(num_buckets);
    for (i, bucket) in buckets.into_iter().enumerate() {
        let bucket_start = start as f64 + i as f64 * bucket_duration;
        let bucket_mid = bucket_start + bucket_duration / 2.0;

        timestamps.push(bucket_mid as u64);

        if let Some((peak, _, state)) = bucket.peak {
            let n = bucket.count as f64;
            capacity.push((bucket.capacity / n).clamp(0.0, 100.0));
            power.push(peak);
            temp.push(bucket.temp / n);
            voltage.push(bucket.voltage / n);
            ac_state.push(state);
        } else {
            ac_state.push(None);
            // Empty bucket — check if a sleep event covers it (for charge interpolation)
            let mid_u64 = bucket_mid as u64;
            let mut interpolated = false;
            for ev in sleep_log {
                let sleep_start = ev.wake_time.saturating_sub(ev.duration_s);
                if mid_u64 >= sleep_start && mid_u64 <= ev.wake_time && ev.duration_s > 0 {
                    let t = (mid_u64 - sleep_start) as f64 / ev.duration_s as f64;
                    capacity.push(
                        (ev.cap_before + t * (ev.cap_after - ev.cap_before)).clamp(0.0, 100.0),
                    );
                    interpolated = true;
                    break;
                }
            }
            if !interpolated {
                capacity.push(f64::NAN);
            }
            power.push(f64::NAN);
            temp.push(f64::NAN);
            voltage.push(f64::NAN);
        }
    }

    TimeframeData {
        timestamps,
        capacity,
        power,
        temp,
        voltage,
        ac_state,
    }
}

// ── Timestamp formatting ────────────────────────────────────────────────────

pub fn format_timestamp_short(ts: u64) -> String {
    let tm = safe_localtime(ts);
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn approx_eq(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn history_sample_csv_roundtrip() {
        let sample = HistorySample {
            timestamp: 1_700_000_000,
            capacity: 55.5,
            power_w: 7.25,
            temp_c: 31.0,
            voltage_v: 12.45,
            ac_online: Some(true),
        };
        let line = sample.to_csv();
        let parsed = HistorySample::from_csv(&line).expect("sample should parse");
        assert_eq!(parsed.timestamp, sample.timestamp);
        assert!(approx_eq(parsed.capacity, sample.capacity, 1e-6));
        assert!(approx_eq(parsed.power_w, sample.power_w, 1e-6));
        assert!(approx_eq(parsed.temp_c, sample.temp_c, 1e-6));
        assert!(approx_eq(parsed.voltage_v, sample.voltage_v, 1e-6));
        assert_eq!(parsed.ac_online, sample.ac_online);
    }

    #[test]
    fn history_sample_csv_backward_compatible_without_ac_state() {
        let line = "1700000000,55.50,7.25,31.0,12.45";
        let parsed = HistorySample::from_csv(line).expect("legacy sample should parse");
        assert_eq!(parsed.timestamp, 1_700_000_000);
        assert_eq!(parsed.ac_online, None);
    }

    #[test]
    fn history_sample_csv_clamps_capacity_pct() {
        let high = HistorySample::from_csv("1700000000,113.50,7.25,31.0,12.45,1")
            .expect("sample should parse");
        let low =
            HistorySample::from_csv("1700000000,-2.00,7.25,31.0,12.45,0").expect("sample parse");
        assert!(approx_eq(high.capacity, 100.0, 1e-6));
        assert!(approx_eq(low.capacity, 0.0, 1e-6));
    }

    #[test]
    fn timeframe_next_cycles() {
        assert!(Timeframe::Live.next() == Timeframe::Hour1);
        assert!(Timeframe::Hour1.next() == Timeframe::Hour6);
        assert!(Timeframe::Hour6.next() == Timeframe::Hour12);
        assert!(Timeframe::Hour12.next() == Timeframe::Hour24);
        assert!(Timeframe::Hour24.next() == Timeframe::Live);
    }

    #[test]
    fn query_timeframe_empty_returns_nan_series() {
        let tf = query_timeframe_at(&[], Timeframe::Hour1, 8, &[], 1_700_000_000);
        assert_eq!(tf.timestamps.len(), 8);
        assert_eq!(tf.capacity.len(), 8);
        assert_eq!(tf.power.len(), 8);
        assert_eq!(tf.temp.len(), 8);
        assert_eq!(tf.voltage.len(), 8);
        assert_eq!(tf.ac_state.len(), 8);
        assert!(tf.capacity.iter().all(|v| v.is_nan()));
        assert!(tf.power.iter().all(|v| v.is_nan()));
        assert!(tf.temp.iter().all(|v| v.is_nan()));
        assert!(tf.voltage.iter().all(|v| v.is_nan()));
        assert!(tf.ac_state.iter().all(|v| v.is_none()));
    }

    #[test]
    fn query_timeframe_uses_history_samples() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let history = vec![HistorySample {
            timestamp: now.saturating_sub(30),
            capacity: 62.0,
            power_w: 9.5,
            temp_c: 34.0,
            voltage_v: 12.3,
            ac_online: Some(false),
        }];

        let tf = query_timeframe_at(&history, Timeframe::Hour1, 12, &[], now);

        assert!(tf
            .capacity
            .iter()
            .any(|v| v.is_finite() && approx_eq(*v, 62.0, 1e-6)));
        assert!(tf
            .power
            .iter()
            .any(|v| v.is_finite() && approx_eq(*v, 9.5, 1e-6)));
        assert!(tf
            .temp
            .iter()
            .any(|v| v.is_finite() && approx_eq(*v, 34.0, 1e-6)));
        assert!(tf
            .voltage
            .iter()
            .any(|v| v.is_finite() && approx_eq(*v, 12.3, 1e-6)));
        assert!(tf.ac_state.contains(&Some(false)));
    }

    #[test]
    fn query_timeframe_does_not_carry_ac_state_into_empty_buckets() {
        let now = 10_000;
        let start = now - Timeframe::Hour1.duration_secs();
        let history = vec![
            HistorySample {
                timestamp: start.saturating_sub(60),
                capacity: 60.0,
                power_w: 3.2,
                temp_c: 31.0,
                voltage_v: 12.0,
                ac_online: Some(true),
            },
            HistorySample {
                timestamp: start + 2_000,
                capacity: 61.0,
                power_w: 8.5,
                temp_c: 31.5,
                voltage_v: 12.1,
                ac_online: Some(true),
            },
        ];
        let tf = query_timeframe_at(&history, Timeframe::Hour1, 4, &[], now);

        assert_eq!(tf.ac_state[0], None);
        assert_eq!(tf.ac_state[1], None);
        assert_eq!(tf.ac_state[2], Some(true));
    }

    #[test]
    fn query_timeframe_uses_pow_max_sample_for_ac_state() {
        let now = 10_000;
        let start = now - Timeframe::Hour1.duration_secs();
        let history = vec![
            HistorySample {
                timestamp: start + 1_900,
                capacity: 61.0,
                power_w: 14.5,
                temp_c: 32.0,
                voltage_v: 12.1,
                ac_online: Some(true),
            },
            HistorySample {
                timestamp: start + 2_100,
                capacity: 61.2,
                power_w: 2.5,
                temp_c: 32.1,
                voltage_v: 12.1,
                ac_online: Some(false),
            },
        ];
        let tf = query_timeframe_at(&history, Timeframe::Hour1, 4, &[], now);

        assert!(approx_eq(tf.power[2], 14.5, 1e-6));
        assert_eq!(tf.ac_state[2], Some(true));
    }

    #[test]
    fn query_timeframe_interpolates_capacity_from_sleep_log() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sleep_log = vec![SleepEvent {
            wake_time: now.saturating_sub(10),
            duration_s: 3500,
            cap_before: 80.0,
            cap_after: 78.0,
            energy_before_wh: 40.0,
            energy_after_wh: 39.0,
            counter: None,
        }];

        let tf = query_timeframe_at(&[], Timeframe::Hour1, 20, &sleep_log, now);
        let finite_caps: Vec<f64> = tf
            .capacity
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .collect();

        assert!(!finite_caps.is_empty());
        assert!(finite_caps.iter().all(|v| *v >= 78.0 && *v <= 80.0));
        assert!(tf.power.iter().all(|v| v.is_nan()));
        assert!(tf.temp.iter().all(|v| v.is_nan()));
        assert!(tf.voltage.iter().all(|v| v.is_nan()));
    }

    #[test]
    fn query_timeframe_clamps_interpolated_capacity_pct() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sleep_log = vec![SleepEvent {
            wake_time: now.saturating_sub(5),
            duration_s: 3500,
            cap_before: 104.0,
            cap_after: 106.0,
            energy_before_wh: 40.0,
            energy_after_wh: 41.0,
            counter: None,
        }];

        let tf = query_timeframe_at(&[], Timeframe::Hour1, 20, &sleep_log, now);
        let finite_caps: Vec<f64> = tf
            .capacity
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .collect();
        assert!(!finite_caps.is_empty());
        assert!(finite_caps.iter().all(|v| *v >= 0.0 && *v <= 100.0));
    }
}

#[test]
fn aggregation_includes_anchor_and_resolves_ties_by_time() {
    let samples = [
        "10000,60,8,30,12,1",
        "9999,64,8,32,12,0",
        "10001,65,15,33,12,0",
    ]
    .map(|line| HistorySample::from_csv(line).unwrap());
    let tf = query_timeframe_at(&samples, Timeframe::Hour1, 10, &[], 10000);
    assert_eq!(tf.capacity[9], 62.0);
    assert_eq!(tf.power[9], 8.0);
    assert_eq!(tf.ac_state[9], Some(true));
}
