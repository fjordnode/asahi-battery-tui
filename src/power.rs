use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

const DRM_MAJOR: u64 = 226;
const NS_PER_SEC: f64 = 1_000_000_000.0;

// Physical upper bounds on dynamic power per unit (protects low-utilization
// background daemons from absorbing trailing 1 Hz SMC filter lag right after a
// heavy workload stops).
const MAX_WATTS_PER_E_CORE: f64 = 1.10;
const MAX_WATTS_PER_P_CORE: f64 = 6.80;
const MAX_WATTS_FULL_GPU: f64 = 18.00;

// Conservative NVMe block-layer dynamic energy coefficients (bytes that actually
// hit storage, excluding page-cache hits).
const NVME_READ_J_PER_BYTE: f64 = 1.5e-9; // ~1.5 mJ / MB
const NVME_WRITE_J_PER_BYTE: f64 = 2.5e-9; // ~2.5 mJ / MB

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMode {
    App,
    Process,
}

impl GroupMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::App => Self::Process,
            Self::Process => Self::App,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::App => "Apps",
            Self::Process => "PIDs",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterKind {
    Efficiency,
    Performance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSourceKind {
    Battery,
    SmcSystem,
    SocPackage,
    RaplPackage,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Normal,
    KernelRollup,
    OtherRollup,
    SystemBaseline,
}

#[derive(Clone, Debug)]
pub struct ProcRow {
    pub pid: u32,
    pub proc_count: usize,
    pub name: String,
    pub cpu_pct: f64,
    pub gpu_pct: f64,
    pub est_power_w: Option<f64>,
    pub kind: RowKind,
}

impl ProcRow {
    pub fn is_system(&self) -> bool {
        self.kind == RowKind::SystemBaseline
    }

    pub fn is_process_entry(&self) -> bool {
        self.kind != RowKind::SystemBaseline
    }
}

#[derive(Clone, Debug)]
pub struct PowerBreakdown {
    pub source: PowerSourceKind,
    pub total_power_w: Option<f64>,
    pub cpu_power_w: Option<f64>,
    pub gpu_power_w: Option<f64>,
    pub system_baseline_w: Option<f64>,
    pub gpu_available: bool,
    pub active_apps: usize,
    pub active_processes: usize,
}

impl Default for PowerBreakdown {
    fn default() -> Self {
        Self {
            source: PowerSourceKind::Unavailable,
            total_power_w: None,
            cpu_power_w: None,
            gpu_power_w: None,
            system_baseline_w: None,
            gpu_available: false,
            active_apps: 0,
            active_processes: 0,
        }
    }
}

// ── Hardware discovery ──────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct CpuTopology {
    pub cpu_clusters: Vec<ClusterKind>,
    pub has_efficiency_cores: bool,
    pub e_core_weight: f64,
    pub p_core_weight: f64,
    pub e_freq_paths: Vec<(PathBuf, u64)>, // (scaling_cur_freq, cpuinfo_max_freq)
    pub p_freq_paths: Vec<(PathBuf, u64)>,
    pub e_time_in_state: Vec<(PathBuf, u64)>, // (stats/time_in_state, cpuinfo_max_freq)
    pub p_time_in_state: Vec<(PathBuf, u64)>,
}

impl CpuTopology {
    pub fn discover() -> Self {
        let num_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .max(1);

        let mut capacities = Vec::with_capacity(num_cpus);
        for cpu in 0..num_cpus {
            let cap_path = format!("/sys/devices/system/cpu/cpu{cpu}/cpu_capacity");
            let cap = read_u64_path(Path::new(&cap_path)).unwrap_or(1024).max(1);
            capacities.push(cap);
        }

        let max_cap = capacities.iter().copied().max().unwrap_or(1024).max(1);
        let min_cap = capacities.iter().copied().min().unwrap_or(max_cap);
        let has_efficiency = min_cap * 100 < max_cap * 85;

        let mut cpu_clusters = Vec::with_capacity(num_cpus);
        let mut e_cap_sum = 0u64;
        let mut e_count = 0u64;
        let mut p_cap_sum = 0u64;
        let mut p_count = 0u64;

        for &cap in &capacities {
            if has_efficiency && cap * 100 < max_cap * 85 {
                cpu_clusters.push(ClusterKind::Efficiency);
                e_cap_sum += cap;
                e_count += 1;
            } else {
                cpu_clusters.push(ClusterKind::Performance);
                p_cap_sum += cap;
                p_count += 1;
            }
        }

        let avg_e_cap = if e_count > 0 {
            e_cap_sum as f64 / e_count as f64
        } else {
            max_cap as f64 * 0.35
        };
        let avg_p_cap = if p_count > 0 {
            p_cap_sum as f64 / p_count as f64
        } else {
            max_cap as f64
        };

        // Dynamic power per core at max OPP scales much steeper than linear IPC
        // capacity (on M1: cap ratio 459/1024 = 0.45, true full-load power ratio
        // is ~0.50W / 4.2W = 0.12 -> ~capacity^2.4). Used only when direct per-cluster
        // SMC rails are absent.
        let e_core_weight = (avg_e_cap / avg_p_cap).powf(2.4).clamp(0.08, 1.0);
        let p_core_weight = 1.0;

        let mut e_freq_paths = Vec::new();
        let mut p_freq_paths = Vec::new();
        let mut e_time_in_state = Vec::new();
        let mut p_time_in_state = Vec::new();
        if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu/cpufreq") {
            let mut dirs: Vec<_> = entries.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for entry in dirs {
                let path = entry.path();
                let fname = entry.file_name().to_string_lossy().to_string();
                if !fname.starts_with("policy") {
                    continue;
                }
                let related = read_trimmed(&path.join("related_cpus"));
                let first_cpu = related
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<usize>().ok());
                let cur_freq = path.join("scaling_cur_freq");
                let tis_path = path.join("stats/time_in_state");
                let max_freq = read_u64_path(&path.join("cpuinfo_max_freq")).unwrap_or(0);
                let cluster = first_cpu.and_then(|c| cpu_clusters.get(c)).copied();
                if cur_freq.exists() && max_freq > 0 {
                    match cluster {
                        Some(ClusterKind::Efficiency) => e_freq_paths.push((cur_freq, max_freq)),
                        _ => p_freq_paths.push((cur_freq, max_freq)),
                    }
                }
                if tis_path.exists() && max_freq > 0 {
                    match cluster {
                        Some(ClusterKind::Efficiency) => e_time_in_state.push((tis_path, max_freq)),
                        _ => p_time_in_state.push((tis_path, max_freq)),
                    }
                }
            }
        }

        Self {
            cpu_clusters,
            has_efficiency_cores: has_efficiency,
            e_core_weight,
            p_core_weight,
            e_freq_paths,
            p_freq_paths,
            e_time_in_state,
            p_time_in_state,
        }
    }

    pub fn num_cpus(&self) -> usize {
        self.cpu_clusters.len().max(1)
    }

    pub fn cluster_of(&self, cpu_id: usize) -> ClusterKind {
        self.cpu_clusters
            .get(cpu_id)
            .copied()
            .unwrap_or(ClusterKind::Performance)
    }

    fn freq_power_scale(paths: &[(PathBuf, u64)]) -> f64 {
        if paths.is_empty() {
            return 1.0;
        }
        let mut sum = 0.0;
        let mut n = 0usize;
        for (cur_path, max_khz) in paths {
            if let Some(cur_khz) = read_u64_path(cur_path) {
                if *max_khz > 0 {
                    let ratio = (cur_khz as f64 / *max_khz as f64).clamp(0.15, 1.2);
                    // V*f scaling approximates P_dyn ~ (f / f_max)^2.2
                    sum += ratio.powf(2.2);
                    n += 1;
                }
            }
        }
        if n > 0 {
            sum / n as f64
        } else {
            1.0
        }
    }

    fn avg_cur_freq_ratio(paths: &[(PathBuf, u64)], default_ratio: f64) -> f64 {
        if paths.is_empty() {
            return default_ratio;
        }
        let mut sum = 0.0;
        let mut n = 0usize;
        for (cur_path, max_khz) in paths {
            if let Some(cur_khz) = read_u64_path(cur_path) {
                if *max_khz > 0 {
                    sum += (cur_khz as f64 / *max_khz as f64).clamp(0.15, 1.15);
                    n += 1;
                }
            }
        }
        if n > 0 {
            sum / n as f64
        } else {
            default_ratio
        }
    }
}

#[derive(Clone, Debug)]
struct RaplCounter {
    energy_uj_path: PathBuf,
    max_range_uj: u64,
}

#[derive(Default)]
struct PowerSensors {
    // Asahi Apple Silicon SMC rails (µW)
    smc_system_uw: Option<PathBuf>,
    smc_soc_uw: Option<PathBuf>,
    smc_e_cluster_uw: Vec<PathBuf>,
    smc_p_cluster_uw: Vec<PathBuf>,
    // Apple AGX GPU telemetry (`agx_stats`)
    agx_stats_path: Option<PathBuf>,
    // Generic Linux GPU hwmon (µW)
    generic_gpu_power_uw: Option<PathBuf>,
    // Intel / AMD RAPL counters (µJ)
    rapl_pkg: Option<RaplCounter>,
    rapl_core: Option<RaplCounter>,
    rapl_uncore: Option<RaplCounter>,
    // Display backlight for battery-only baseline separation
    backlight_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Default, Debug)]
struct InstantRailSample {
    smc_system_w: Option<f64>,
    smc_soc_w: Option<f64>,
    smc_e_w: Option<f64>,
    smc_p_w: Option<f64>,
    gpu_w: Option<f64>,
    agx_busy_ns: Option<u64>,
    backlight_w: Option<f64>,
}

impl PowerSensors {
    fn discover() -> Self {
        let mut s = Self::default();

        // 1. Scan /sys/class/hwmon for macsmc_hwmon and generic GPU hwmon
        if let Ok(entries) = fs::read_dir("/sys/class/hwmon") {
            let mut dirs: Vec<_> = entries.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for entry in dirs {
                let hwmon = entry.path();
                let name = read_trimmed(&hwmon.join("name"));
                if name == "macsmc_hwmon" {
                    Self::discover_macsmc(&hwmon, &mut s);
                } else if matches!(name.as_str(), "amdgpu" | "i915" | "xe" | "nouveau")
                    && s.generic_gpu_power_uw.is_none()
                {
                    for cand in ["power1_average", "power1_input"] {
                        let p = hwmon.join(cand);
                        if p.exists() {
                            s.generic_gpu_power_uw = Some(p);
                            break;
                        }
                    }
                }
            }
        }

        // 2. Scan /sys/class/drm/card*/device/agx_stats for Apple AGX GPU
        if let Ok(entries) = fs::read_dir("/sys/class/drm") {
            let mut dirs: Vec<_> = entries.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for entry in dirs {
                let fname = entry.file_name().to_string_lossy().to_string();
                if !fname.starts_with("card") || fname.contains('-') {
                    continue;
                }
                let agx = entry.path().join("device/agx_stats");
                if agx.exists() {
                    s.agx_stats_path = fs::canonicalize(&agx).ok().or(Some(agx));
                    break;
                }
            }
        }

        // 3. Scan /sys/class/powercap for RAPL energy counters (x86 fallback)
        if let Ok(entries) = fs::read_dir("/sys/class/powercap") {
            let mut dirs: Vec<_> = entries.flatten().collect();
            dirs.sort_by_key(|e| e.file_name());
            for entry in dirs {
                let path = entry.path();
                let energy = path.join("energy_uj");
                if !energy.exists() {
                    continue;
                }
                // Check readability (on some kernels energy_uj is 0400 root)
                if fs::read_to_string(&energy).is_err() {
                    continue;
                }
                let zone_name = read_trimmed(&path.join("name"));
                let max_range_uj = read_u64_path(&path.join("max_energy_range_uj")).unwrap_or(0);
                let counter = RaplCounter {
                    energy_uj_path: energy,
                    max_range_uj,
                };
                if zone_name.starts_with("package") && s.rapl_pkg.is_none() {
                    s.rapl_pkg = Some(counter);
                } else if zone_name == "core" && s.rapl_core.is_none() {
                    s.rapl_core = Some(counter);
                } else if (zone_name == "uncore" || zone_name == "gpu") && s.rapl_uncore.is_none() {
                    s.rapl_uncore = Some(counter);
                }
            }
        }

        // 4. Scan /sys/class/backlight for screen power estimation fallback
        if let Ok(entries) = fs::read_dir("/sys/class/backlight") {
            if let Some(first) = entries.flatten().next() {
                s.backlight_dir = Some(first.path());
            }
        }

        s
    }

    fn discover_macsmc(hwmon: &Path, s: &mut Self) {
        let mut heatpipe_fallback = None;
        let Ok(files) = fs::read_dir(hwmon) else {
            return;
        };
        let mut entries: Vec<_> = files.flatten().collect();
        entries.sort_by_key(|e| e.file_name());

        for f in entries {
            let fname = f.file_name().to_string_lossy().to_string();
            if !fname.starts_with("power") || !fname.ends_with("_label") {
                continue;
            }
            let input_path = hwmon.join(fname.replace("_label", "_input"));
            if !input_path.exists() {
                continue;
            }
            let label = read_trimmed(&f.path());
            let lower = label.to_ascii_lowercase();
            if lower == "total system power" {
                s.smc_system_uw = Some(input_path);
            } else if lower.starts_with("soc ") || lower == "soc" {
                s.smc_soc_uw = Some(input_path);
            } else if lower == "heatpipe power" {
                heatpipe_fallback = Some(input_path);
            } else if lower.starts_with("e-cluster")
                || lower.starts_with("e0-cluster")
                || lower.starts_with("e1-cluster")
            {
                s.smc_e_cluster_uw.push(input_path);
            } else if lower.starts_with("p-cluster")
                || lower.starts_with("p0-cluster")
                || lower.starts_with("p1-cluster")
                || lower.starts_with("p2-cluster")
            {
                s.smc_p_cluster_uw.push(input_path);
            } else if lower.starts_with("gpu ") && s.generic_gpu_power_uw.is_none() {
                // Fallback hardware GPU rail (e.g. `GPU PP1b` on M2) if `agx_stats` is absent
                s.generic_gpu_power_uw = Some(input_path);
            }
        }

        if s.smc_soc_uw.is_none() {
            s.smc_soc_uw = heatpipe_fallback;
        }
    }

    fn read_instant(&self) -> InstantRailSample {
        let read_uw = |p: &Path| -> Option<f64> {
            let v = read_i64_path(p)?;
            Some((v.max(0) as f64) / 1_000_000.0)
        };
        let sum_uw = |paths: &[PathBuf]| -> Option<f64> {
            if paths.is_empty() {
                return None;
            }
            let mut total = 0.0;
            let mut any = false;
            for p in paths {
                if let Some(w) = read_uw(p) {
                    total += w;
                    any = true;
                }
            }
            any.then_some(total)
        };

        let (mut gpu_w, agx_busy_ns) = if let Some(ref agx) = self.agx_stats_path {
            parse_agx_stats(&fs::read_to_string(agx).unwrap_or_default())
        } else {
            (None, None)
        };
        if gpu_w.is_none() {
            if let Some(ref gp) = self.generic_gpu_power_uw {
                gpu_w = read_uw(gp);
            }
        }

        let backlight_w = self.backlight_dir.as_deref().and_then(estimate_backlight_w);

        InstantRailSample {
            smc_system_w: self.smc_system_uw.as_deref().and_then(read_uw),
            smc_soc_w: self.smc_soc_uw.as_deref().and_then(read_uw),
            smc_e_w: sum_uw(&self.smc_e_cluster_uw),
            smc_p_w: sum_uw(&self.smc_p_cluster_uw),
            gpu_w,
            agx_busy_ns,
            backlight_w,
        }
    }

    fn has_gpu_telemetry(&self) -> bool {
        self.agx_stats_path.is_some()
            || self.generic_gpu_power_uw.is_some()
            || self.rapl_uncore.is_some()
    }
}

fn parse_agx_stats(contents: &str) -> (Option<f64>, Option<u64>) {
    let mut power_w = None;
    let mut busy_ns = None;
    for line in contents.lines() {
        let mut parts = line.split_whitespace();
        match (parts.next(), parts.next()) {
            (Some("power_mw"), Some(val)) => {
                if let Ok(mw) = val.parse::<f64>() {
                    power_w = Some((mw / 1000.0).max(0.0));
                }
            }
            (Some("busy_ns"), Some(val)) => {
                if let Ok(ns) = val.parse::<u64>() {
                    busy_ns = Some(ns);
                }
            }
            _ => {}
        }
    }
    (power_w, busy_ns)
}

fn estimate_backlight_w(dir: &Path) -> Option<f64> {
    let bl_power = read_i64_path(&dir.join("bl_power")).unwrap_or(0);
    if bl_power != 0 {
        return Some(0.0); // panel blanked
    }
    let max_b = read_u64_path(&dir.join("max_brightness"))?;
    if max_b == 0 {
        return None;
    }
    let cur_b = read_u64_path(&dir.join("actual_brightness"))
        .or_else(|| read_u64_path(&dir.join("brightness")))?;
    let frac = (cur_b as f64 / max_b as f64).clamp(0.0, 1.0);
    // Typical 13"-16" laptop panel + TCON: ~0.45W panel controller + up to ~3.4W LED backlight
    Some(0.45 + 3.40 * frac)
}

// ── Time-integrated rail accumulator ────────────────────────────────────────

#[derive(Default)]
struct RailAccumulator {
    last_sample_at: Option<Instant>,
    last_sample: Option<InstantRailSample>,
    last_bat_discharging_w: Option<f64>,

    dur_smc_sys: f64,
    energy_smc_sys_j: f64,

    dur_smc_soc: f64,
    energy_smc_soc_j: f64,

    dur_smc_e: f64,
    energy_smc_e_j: f64,

    dur_smc_p: f64,
    energy_smc_p_j: f64,

    dur_gpu: f64,
    energy_gpu_j: f64,

    dur_backlight: f64,
    energy_backlight_j: f64,

    dur_bat_discharge: f64,
    energy_bat_discharge_j: f64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct AveragedRails {
    pub smc_system_w: Option<f64>,
    pub smc_soc_w: Option<f64>,
    pub smc_e_w: Option<f64>,
    pub smc_p_w: Option<f64>,
    pub gpu_w: Option<f64>,
    pub backlight_w: Option<f64>,
    pub bat_discharging_w: Option<f64>,
    pub rapl_pkg_w: Option<f64>,
    pub rapl_core_w: Option<f64>,
    pub rapl_uncore_w: Option<f64>,
}

impl RailAccumulator {
    fn push(&mut self, now: Instant, sample: InstantRailSample, bat_discharging_w: Option<f64>) {
        if let (Some(prev_t), Some(prev_s)) = (self.last_sample_at, self.last_sample) {
            let dt = now.saturating_duration_since(prev_t).as_secs_f64();
            if dt > 0.0 && dt < 30.0 {
                let acc = |dur: &mut f64, ej: &mut f64, a: Option<f64>, b: Option<f64>| {
                    if let Some(w) = midpoint_opt(a, b) {
                        *dur += dt;
                        *ej += w * dt;
                    }
                };
                acc(
                    &mut self.dur_smc_sys,
                    &mut self.energy_smc_sys_j,
                    prev_s.smc_system_w,
                    sample.smc_system_w,
                );
                acc(
                    &mut self.dur_smc_soc,
                    &mut self.energy_smc_soc_j,
                    prev_s.smc_soc_w,
                    sample.smc_soc_w,
                );
                acc(
                    &mut self.dur_smc_e,
                    &mut self.energy_smc_e_j,
                    prev_s.smc_e_w,
                    sample.smc_e_w,
                );
                acc(
                    &mut self.dur_smc_p,
                    &mut self.energy_smc_p_j,
                    prev_s.smc_p_w,
                    sample.smc_p_w,
                );
                acc(
                    &mut self.dur_gpu,
                    &mut self.energy_gpu_j,
                    prev_s.gpu_w,
                    sample.gpu_w,
                );
                acc(
                    &mut self.dur_backlight,
                    &mut self.energy_backlight_j,
                    prev_s.backlight_w,
                    sample.backlight_w,
                );
                acc(
                    &mut self.dur_bat_discharge,
                    &mut self.energy_bat_discharge_j,
                    self.last_bat_discharging_w,
                    bat_discharging_w,
                );
            }
        }
        self.last_sample_at = Some(now);
        self.last_sample = Some(sample);
        self.last_bat_discharging_w = bat_discharging_w;
    }

    fn finish_window(&mut self) -> AveragedRails {
        let latest = self.last_sample.unwrap_or_default();
        let avg = |dur: f64, ej: f64, fallback: Option<f64>| -> Option<f64> {
            if dur > 1e-4 {
                Some(ej / dur)
            } else {
                fallback
            }
        };
        let out = AveragedRails {
            smc_system_w: avg(self.dur_smc_sys, self.energy_smc_sys_j, latest.smc_system_w),
            smc_soc_w: avg(self.dur_smc_soc, self.energy_smc_soc_j, latest.smc_soc_w),
            smc_e_w: avg(self.dur_smc_e, self.energy_smc_e_j, latest.smc_e_w),
            smc_p_w: avg(self.dur_smc_p, self.energy_smc_p_j, latest.smc_p_w),
            gpu_w: avg(self.dur_gpu, self.energy_gpu_j, latest.gpu_w),
            backlight_w: avg(
                self.dur_backlight,
                self.energy_backlight_j,
                latest.backlight_w,
            ),
            bat_discharging_w: avg(
                self.dur_bat_discharge,
                self.energy_bat_discharge_j,
                self.last_bat_discharging_w,
            ),
            rapl_pkg_w: None,
            rapl_core_w: None,
            rapl_uncore_w: None,
        };

        self.dur_smc_sys = 0.0;
        self.energy_smc_sys_j = 0.0;
        self.dur_smc_soc = 0.0;
        self.energy_smc_soc_j = 0.0;
        self.dur_smc_e = 0.0;
        self.energy_smc_e_j = 0.0;
        self.dur_smc_p = 0.0;
        self.energy_smc_p_j = 0.0;
        self.dur_gpu = 0.0;
        self.energy_gpu_j = 0.0;
        self.dur_backlight = 0.0;
        self.energy_backlight_j = 0.0;
        self.dur_bat_discharge = 0.0;
        self.energy_bat_discharge_j = 0.0;

        out
    }
}

fn midpoint_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(0.5 * (x + y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

// ── Procfs & DRM fdinfo state ───────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct ProcKey {
    pid: u32,
    starttime: u64,
}

struct PrevProcCpu {
    key: ProcKey,
    ppid: u32,
    name: String,
    is_kernel_thread: bool,
    run_time_ns: u64,
    children_ticks: u64,
    thread_ns: HashMap<u32, u64>,
}

#[derive(Clone, Default)]
struct WindowProcAccum {
    pid: u32,
    ppid: u32,
    name: String,
    is_kernel_thread: bool,
    e_ns: u64,
    p_ns: u64,
    gpu_ns: u64,
    io_read_bytes: u64,
    io_write_bytes: u64,
    exited: bool,
}

#[derive(Clone, Debug)]
struct ParsedStat {
    comm: String,
    ppid: u32,
    utime: u64,
    stime: u64,
    cutime: u64,
    cstime: u64,
    num_threads: u32,
    starttime: u64,
    processor: usize,
}

#[derive(Clone, Copy, Default)]
struct CpuTickPair {
    busy: u64,
    irq: u64,
    online: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DrmClientKey {
    driver: String,
    client_id: u64,
}

// ── Main Process & Power Tracker ────────────────────────────────────────────

pub struct ProcessPowerTracker {
    pub topology: CpuTopology,
    sensors: PowerSensors,
    rails: RailAccumulator,
    clk_tck_ns: u64,

    // Adaptive idle floors
    soc_idle_floor_w: Option<f64>,
    gpu_idle_floor_w: Option<f64>,
    generic_idle_floor_w: Option<f64>,

    // Sub-interval CPU tracking
    prev_per_cpu_ticks: Vec<CpuTickPair>,
    prev_procs: HashMap<u32, PrevProcCpu>,
    name_cache: HashMap<ProcKey, String>,

    // Current UI-window accumulators
    window_started_at: Instant,
    window_irq_ns: u64,
    window_kernel_e_busy_ns: u64,
    window_kernel_p_busy_ns: u64,
    window_procs: HashMap<ProcKey, WindowProcAccum>,
    // Track how much exited-child CPU ns was already directly captured per parent PID
    window_captured_exited_child_ns: HashMap<u32, u64>,

    // Window-boundary counters (GPU DRM, AGX busy_ns, RAPL, disk I/O, cpufreq time_in_state)
    prev_agx_busy_ns: Option<u64>,
    prev_drm_clients: HashMap<DrmClientKey, u64>,
    cached_drm_fds: HashMap<u32, Vec<String>>,
    drm_scanned_pids: HashSet<u32>,
    drm_rescan_counter: u64,
    my_uid: u32,
    prev_io_bytes: HashMap<ProcKey, (u64, u64)>,
    prev_rapl_pkg_uj: Option<u64>,
    prev_rapl_core_uj: Option<u64>,
    prev_rapl_uncore_uj: Option<u64>,
    prev_e_tis: Vec<Vec<(u64, u64)>>,
    prev_p_tis: Vec<Vec<(u64, u64)>>,

    // Full sorted entries for the latest interval (sliced dynamically by UI viewport height
    // so `System / display & hardware` is never clipped off-screen).
    last_app_entries: Vec<ProcRow>,
    last_pid_entries: Vec<ProcRow>,
    pub last_breakdown: PowerBreakdown,
}

impl ProcessPowerTracker {
    pub fn new() -> Self {
        let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let hz = if clk_tck > 0 { clk_tck as u64 } else { 100 };
        let clk_tck_ns = (1_000_000_000 / hz).max(1);

        let prev_e_tis = topology_read_tis(&[]);
        let prev_p_tis = topology_read_tis(&[]);
        let _ = (prev_e_tis, prev_p_tis);

        let topology = CpuTopology::discover();
        let sensors = PowerSensors::discover();
        let init_e_tis = topology_read_tis(&topology.e_time_in_state);
        let init_p_tis = topology_read_tis(&topology.p_time_in_state);
        let now = Instant::now();

        let mut tracker = Self {
            topology,
            sensors,
            rails: RailAccumulator::default(),
            clk_tck_ns,
            soc_idle_floor_w: None,
            gpu_idle_floor_w: None,
            generic_idle_floor_w: None,
            prev_per_cpu_ticks: Vec::new(),
            prev_procs: HashMap::new(),
            name_cache: HashMap::new(),
            window_started_at: now,
            window_irq_ns: 0,
            window_kernel_e_busy_ns: 0,
            window_kernel_p_busy_ns: 0,
            window_procs: HashMap::new(),
            window_captured_exited_child_ns: HashMap::new(),
            prev_agx_busy_ns: None,
            prev_drm_clients: HashMap::new(),
            cached_drm_fds: HashMap::new(),
            drm_scanned_pids: HashSet::new(),
            drm_rescan_counter: 0,
            my_uid: unsafe { libc::geteuid() },
            prev_io_bytes: HashMap::new(),
            prev_rapl_pkg_uj: None,
            prev_rapl_core_uj: None,
            prev_rapl_uncore_uj: None,
            prev_e_tis: init_e_tis,
            prev_p_tis: init_p_tis,
            last_app_entries: Vec::new(),
            last_pid_entries: Vec::new(),
            last_breakdown: PowerBreakdown::default(),
        };

        // Prime initial proc/name/DRM/IO caches *before* setting the CPU baseline so
        // one-time startup procfs discovery isn't charged into our own first window.
        tracker.subsample_cpu();
        let _ = tracker.collect_drm_client_deltas(true);
        let _ = tracker.collect_io_deltas();

        // Re-baseline CPU & hardware counters cleanly after cold discovery finishes
        let post_prime = Instant::now();
        let snap = tracker.sensors.read_instant();
        tracker.prev_agx_busy_ns = snap.agx_busy_ns;
        tracker.rails = RailAccumulator::default();
        tracker.rails.push(post_prime, snap, None);
        tracker.prev_e_tis = topology_read_tis(&tracker.topology.e_time_in_state);
        tracker.prev_p_tis = topology_read_tis(&tracker.topology.p_time_in_state);
        tracker.prev_rapl_pkg_uj = tracker
            .sensors
            .rapl_pkg
            .as_ref()
            .and_then(|c| read_u64_path(&c.energy_uj_path));
        tracker.prev_rapl_core_uj = tracker
            .sensors
            .rapl_core
            .as_ref()
            .and_then(|c| read_u64_path(&c.energy_uj_path));
        tracker.prev_rapl_uncore_uj = tracker
            .sensors
            .rapl_uncore
            .as_ref()
            .and_then(|c| read_u64_path(&c.energy_uj_path));

        tracker.subsample_cpu();
        tracker.reset_window(Instant::now());
        tracker
    }

    pub fn entries_for(&self, mode: GroupMode) -> &[ProcRow] {
        match mode {
            GroupMode::App => &self.last_app_entries,
            GroupMode::Process => &self.last_pid_entries,
        }
    }

    #[cfg(test)]
    pub fn rows_for(&self, mode: GroupMode, max_rows: usize) -> Vec<ProcRow> {
        build_visible_rows(
            self.entries_for(mode),
            self.last_breakdown.total_power_w,
            max_rows,
            mode,
        )
    }

    /// Lightweight ~250ms hardware rail poll (<0.05ms overhead, no terminal redraw).
    pub fn subsample_rails(&mut self, battery_discharging_w: Option<f64>) {
        let now = Instant::now();
        let snap = self.sensors.read_instant();
        self.rails.push(now, snap, battery_discharging_w);
    }

    /// Sample process-wide CPU time and track sub-second E/P core migrations.
    pub fn subsample_cpu(&mut self) {
        let cur_cpu_ticks = read_per_cpu_stat();
        let mut kernel_e_busy_ns = 0u64;
        let mut kernel_p_busy_ns = 0u64;

        if !self.prev_per_cpu_ticks.is_empty() {
            for (cpu_id, cur) in cur_cpu_ticks.iter().enumerate() {
                if let Some(prev) = self.prev_per_cpu_ticks.get(cpu_id) {
                    if !cur.online || !prev.online {
                        continue;
                    }
                    self.window_irq_ns += cur
                        .irq
                        .saturating_sub(prev.irq)
                        .saturating_mul(self.clk_tck_ns);
                    let delta_busy_ns = cur
                        .busy
                        .saturating_sub(prev.busy)
                        .saturating_mul(self.clk_tck_ns);
                    match self.topology.cluster_of(cpu_id) {
                        ClusterKind::Efficiency => kernel_e_busy_ns += delta_busy_ns,
                        ClusterKind::Performance => kernel_p_busy_ns += delta_busy_ns,
                    }
                }
            }
        }
        let have_prev = !self.prev_per_cpu_ticks.is_empty();
        self.prev_per_cpu_ticks = cur_cpu_ticks;

        let Ok(entries) = fs::read_dir("/proc") else {
            return;
        };

        let mut seen_pids = HashSet::with_capacity(self.prev_procs.len() + 32);
        let mut slice_deltas: Vec<(ProcKey, u32, String, bool, u64, u64)> = Vec::new();

        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            seen_pids.insert(pid);

            // /proc/PID/schedstat covers only the leader. A sleeping leader
            // can have busy worker threads. Use thread-group utime + stime.
            let Some(st) = read_parsed_stat(&format!("/proc/{pid}/stat")) else {
                continue;
            };
            let key = ProcKey {
                pid,
                starttime: st.starttime,
            };
            let is_kthread = pid == 2 || st.ppid == 2;
            let run_time_ns = st
                .utime
                .saturating_add(st.stime)
                .saturating_mul(self.clk_tck_ns);
            if self
                .prev_procs
                .get(&pid)
                .is_some_and(|prev| prev.key == key && prev.run_time_ns == run_time_ns)
            {
                continue;
            }
            let children_ticks = st.cutime.saturating_add(st.cstime);

            let name = self
                .name_cache
                .entry(key)
                .or_insert_with(|| {
                    if is_kthread {
                        normalize_app_label(&st.comm)
                    } else {
                        resolve_process_name(pid, &st.comm)
                    }
                })
                .clone();

            let prev_for_key = self.prev_procs.get(&pid).filter(|p| p.key == key);

            if have_prev {
                if let Some(prev) = prev_for_key {
                    let proc_delta_ns = run_time_ns.saturating_sub(prev.run_time_ns);
                    let mut thread_map = HashMap::new();
                    let (e_ns, p_ns) = if proc_delta_ns == 0 {
                        (0, 0)
                    } else if st.num_threads <= 1 || proc_delta_ns < 4_000_000 {
                        match self.topology.cluster_of(st.processor) {
                            ClusterKind::Efficiency => (proc_delta_ns, 0),
                            ClusterKind::Performance => (0, proc_delta_ns),
                        }
                    } else {
                        self.read_multithread_split(
                            pid,
                            proc_delta_ns,
                            st.processor,
                            &prev.thread_ns,
                            &mut thread_map,
                        )
                    };

                    if e_ns > 0 || p_ns > 0 {
                        slice_deltas.push((key, st.ppid, name.clone(), is_kthread, e_ns, p_ns));
                    }

                    // Update prev state (preserve existing untouched thread baselines)
                    if let Some(p_mut) = self.prev_procs.get_mut(&pid) {
                        p_mut.ppid = st.ppid;
                        p_mut.name = name;
                        p_mut.is_kernel_thread = is_kthread;
                        p_mut.run_time_ns = run_time_ns;
                        for (tid, tns) in thread_map {
                            p_mut.thread_ns.insert(tid, tns);
                        }
                    }
                    continue;
                } else {
                    // Brand-new process born inside this slice! All of its accumulated
                    // `run_time_ns` so far happened during this window.
                    if run_time_ns > 0 {
                        let (e_ns, p_ns) = match self.topology.cluster_of(st.processor) {
                            ClusterKind::Efficiency => (run_time_ns, 0),
                            ClusterKind::Performance => (0, run_time_ns),
                        };
                        slice_deltas.push((key, st.ppid, name.clone(), is_kthread, e_ns, p_ns));
                    }
                }
            }

            // Initialize baseline for new PID (or priming pass)
            let mut thread_ns = HashMap::new();
            if st.num_threads > 1 {
                if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
                    for t_entry in tasks.flatten() {
                        if let Ok(tid) = t_entry.file_name().to_string_lossy().parse::<u32>() {
                            if let Some(tns) =
                                read_schedstat_ns(&format!("/proc/{pid}/task/{tid}/schedstat"))
                            {
                                thread_ns.insert(tid, tns);
                            }
                        }
                    }
                }
            }
            self.prev_procs.insert(
                pid,
                PrevProcCpu {
                    key,
                    ppid: st.ppid,
                    name,
                    is_kernel_thread: is_kthread,
                    run_time_ns,
                    children_ticks,
                    thread_ns,
                },
            );
        }

        // Handle processes that exited during this slice: mark exited in window
        // and record how much CPU time we already directly captured under their ppid
        // so parent `cutime + cstime` reaping never double-counts them!
        let dead_pids: Vec<u32> = self
            .prev_procs
            .keys()
            .copied()
            .filter(|pid| !seen_pids.contains(pid))
            .collect();
        for pid in dead_pids {
            if let Some(dead) = self.prev_procs.remove(&pid) {
                if let Some(accum) = self.window_procs.get_mut(&dead.key) {
                    accum.exited = true;
                    let captured = accum.e_ns.saturating_add(accum.p_ns);
                    *self
                        .window_captured_exited_child_ns
                        .entry(dead.ppid)
                        .or_insert(0) += captured;
                }
                self.cached_drm_fds.remove(&pid);
                self.drm_scanned_pids.remove(&pid);
            }
        }

        if !have_prev {
            return;
        }

        // Rebalance intra-slice E/P migration overflow against `/proc/stat` cluster truth
        let rebalanced = rebalance_cluster_migrations(
            slice_deltas,
            kernel_e_busy_ns,
            kernel_p_busy_ns,
            self.topology.has_efficiency_cores,
        );

        self.window_kernel_e_busy_ns = self
            .window_kernel_e_busy_ns
            .saturating_add(kernel_e_busy_ns);
        self.window_kernel_p_busy_ns = self
            .window_kernel_p_busy_ns
            .saturating_add(kernel_p_busy_ns);

        for (key, ppid, name, is_kthread, e_ns, p_ns) in rebalanced {
            let entry = self
                .window_procs
                .entry(key)
                .or_insert_with(|| WindowProcAccum {
                    pid: key.pid,
                    ppid,
                    name: name.clone(),
                    is_kernel_thread: is_kthread,
                    ..Default::default()
                });
            entry.ppid = ppid;
            entry.name = name;
            entry.is_kernel_thread = is_kthread;
            entry.e_ns = entry.e_ns.saturating_add(e_ns);
            entry.p_ns = entry.p_ns.saturating_add(p_ns);
        }
    }

    fn read_multithread_split(
        &self,
        pid: u32,
        proc_delta_ns: u64,
        fallback_cpu: usize,
        prev_threads: &HashMap<u32, u64>,
        updated_threads: &mut HashMap<u32, u64>,
    ) -> (u64, u64) {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            return match self.topology.cluster_of(fallback_cpu) {
                ClusterKind::Efficiency => (proc_delta_ns, 0),
                ClusterKind::Performance => (0, proc_delta_ns),
            };
        };

        let mut e_ns = 0u64;
        let mut p_ns = 0u64;

        for t_entry in tasks.flatten() {
            let Ok(tid) = t_entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let sched_path = format!("/proc/{pid}/task/{tid}/schedstat");
            let Some(tns) = read_schedstat_ns(&sched_path) else {
                continue;
            };
            let prev_tns = prev_threads.get(&tid).copied().unwrap_or(0);
            if tns == prev_tns {
                continue;
            }
            updated_threads.insert(tid, tns);
            let delta = tns.saturating_sub(prev_tns);
            let cpu_id = read_task_processor(&format!("/proc/{pid}/task/{tid}/stat"))
                .unwrap_or(fallback_cpu);
            match self.topology.cluster_of(cpu_id) {
                ClusterKind::Efficiency => e_ns += delta,
                ClusterKind::Performance => p_ns += delta,
            }
        }

        let thread_sum = e_ns.saturating_add(p_ns);
        if thread_sum == 0 {
            match self.topology.cluster_of(fallback_cpu) {
                ClusterKind::Efficiency => (proc_delta_ns, 0),
                ClusterKind::Performance => (0, proc_delta_ns),
            }
        } else {
            // Thread samples may span several ticks or omit exited threads.
            // Use them only as weights, preserving the process-wide total.
            let e = (proc_delta_ns as u128 * e_ns as u128 / thread_sum as u128) as u64;
            (e, proc_delta_ns - e)
        }
    }

    /// Complete the UI refresh interval, attribute Watts to all active processes
    /// and app groups, and reset accumulators for the next interval.
    pub fn finish_interval(&mut self, battery_discharging_w: Option<f64>) {
        let now = Instant::now();
        let snap = self.sensors.read_instant();
        self.rails.push(now, snap, battery_discharging_w);
        self.subsample_cpu();

        let wall_s = now
            .saturating_duration_since(self.window_started_at)
            .as_secs_f64()
            .max(0.05);
        let wall_ns = (wall_s * NS_PER_SEC) as u64;

        // 1. Build live parent tree from cached `prev_procs` (zero extra syscalls!)
        //    and inspect `cutime + cstime` only on parent PIDs that actually had a
        //    child exit or ran inside this window.
        let mut live_tree: HashMap<u32, (u32, String, ProcKey)> =
            HashMap::with_capacity(self.prev_procs.len());
        let mut candidate_reapers: Vec<u32> = Vec::new();
        for (&pid, p) in &self.prev_procs {
            live_tree.insert(pid, (p.ppid, p.name.clone(), p.key));
            if !p.is_kernel_thread
                && (self.window_captured_exited_child_ns.contains_key(&pid)
                    || self.window_procs.contains_key(&p.key))
            {
                candidate_reapers.push(pid);
            }
        }
        for pid in candidate_reapers {
            if let Some(st) = read_parsed_stat(&format!("/proc/{pid}/stat")) {
                let key = ProcKey {
                    pid,
                    starttime: st.starttime,
                };
                let cur_children_ticks = st.cutime.saturating_add(st.cstime);
                if let Some(prev) = self.prev_procs.get_mut(&pid) {
                    if prev.key == key {
                        prev.ppid = st.ppid;
                        if cur_children_ticks > prev.children_ticks {
                            let reaped_ns = (cur_children_ticks - prev.children_ticks)
                                .saturating_mul(self.clk_tck_ns);
                            let already_captured = self
                                .window_captured_exited_child_ns
                                .get(&pid)
                                .copied()
                                .unwrap_or(0);
                            let uncaptured_ns = reaped_ns.saturating_sub(already_captured);
                            if uncaptured_ns > 0 {
                                let name = prev.name.clone();
                                let entry = self.window_procs.entry(key).or_insert_with(|| {
                                    WindowProcAccum {
                                        pid,
                                        ppid: st.ppid,
                                        name,
                                        is_kernel_thread: false,
                                        ..Default::default()
                                    }
                                });
                                match self.topology.cluster_of(st.processor) {
                                    ClusterKind::Efficiency => {
                                        entry.e_ns = entry.e_ns.saturating_add(uncaptured_ns)
                                    }
                                    ClusterKind::Performance => {
                                        entry.p_ns = entry.p_ns.saturating_add(uncaptured_ns)
                                    }
                                }
                            }
                        }
                        prev.children_ticks = cur_children_ticks;
                    }
                }
            }
        }

        // Prune stale name_cache & prev_io_bytes entries periodically
        if self.name_cache.len() > 4096 {
            let live_keys: HashSet<ProcKey> = self.prev_procs.values().map(|p| p.key).collect();
            self.name_cache.retain(|k, _| live_keys.contains(k));
            self.prev_io_bytes.retain(|k, _| live_keys.contains(k));
        }

        // 2. Collect DRM GPU per-process engine deltas (scan new user PIDs immediately;
        //    full FD refresh only every 20 ticks = ~60s to keep self-CPU minimal).
        self.drm_rescan_counter = self.drm_rescan_counter.wrapping_add(1);
        let full_fd_rescan =
            self.drm_rescan_counter.is_multiple_of(20) || self.drm_scanned_pids.is_empty();
        let drm_pid_deltas = self.collect_drm_client_deltas(full_fd_rescan);
        for (pid, gpu_ns) in drm_pid_deltas {
            if gpu_ns == 0 {
                continue;
            }
            if let Some(&(ppid, ref name, key)) = live_tree.get(&pid) {
                let entry = self
                    .window_procs
                    .entry(key)
                    .or_insert_with(|| WindowProcAccum {
                        pid,
                        ppid,
                        name: name.clone(),
                        is_kernel_thread: pid == 2 || ppid == 2,
                        ..Default::default()
                    });
                entry.gpu_ns = entry.gpu_ns.saturating_add(gpu_ns);
            }
        }

        let agx_busy_delta_ns = match (self.prev_agx_busy_ns, snap.agx_busy_ns) {
            (Some(prev), Some(cur)) => Some(cur.saturating_sub(prev)),
            _ => None,
        };
        self.prev_agx_busy_ns = snap.agx_busy_ns;

        // 3. Collect disk block-layer I/O deltas
        let io_deltas = self.collect_io_deltas();
        for (key, (rb, wb)) in io_deltas {
            if rb == 0 && wb == 0 {
                continue;
            }
            if let Some(&(ppid, ref name, _)) = live_tree.get(&key.pid) {
                let entry = self
                    .window_procs
                    .entry(key)
                    .or_insert_with(|| WindowProcAccum {
                        pid: key.pid,
                        ppid,
                        name: name.clone(),
                        is_kernel_thread: key.pid == 2 || ppid == 2,
                        ..Default::default()
                    });
                entry.io_read_bytes = entry.io_read_bytes.saturating_add(rb);
                entry.io_write_bytes = entry.io_write_bytes.saturating_add(wb);
            }
        }

        // 4. Finalize averaged hardware rails + RAPL + cpufreq time_in_state active freq ratios
        let mut avg_rails = self.rails.finish_window();
        // When actively discharging on battery, match the exact live battery power draw
        // displayed in the Battery panel (`bq20z451` already time-averages internally).
        if let Some(live_bat_w) = battery_discharging_w.filter(|&w| w > 0.01) {
            avg_rails.bat_discharging_w = Some(live_bat_w);
        }
        avg_rails.rapl_pkg_w = read_rapl_watts(
            self.sensors.rapl_pkg.as_ref(),
            &mut self.prev_rapl_pkg_uj,
            wall_s,
        );
        avg_rails.rapl_core_w = read_rapl_watts(
            self.sensors.rapl_core.as_ref(),
            &mut self.prev_rapl_core_uj,
            wall_s,
        );
        avg_rails.rapl_uncore_w = read_rapl_watts(
            self.sensors.rapl_uncore.as_ref(),
            &mut self.prev_rapl_uncore_uj,
            wall_s,
        );

        let cur_e_tis = topology_read_tis(&self.topology.e_time_in_state);
        let cur_p_tis = topology_read_tis(&self.topology.p_time_in_state);
        let sum_e_proc_ns: u64 = self.window_procs.values().map(|p| p.e_ns).sum();
        let sum_p_proc_ns: u64 = self.window_procs.values().map(|p| p.p_ns).sum();
        let e_busy_s = self.window_kernel_e_busy_ns.max(sum_e_proc_ns) as f64 / NS_PER_SEC;
        let p_busy_s = self.window_kernel_p_busy_ns.max(sum_p_proc_ns) as f64 / NS_PER_SEC;

        let e_freq_ratio = active_freq_ratio_from_tis(
            &self.topology.e_time_in_state,
            &self.prev_e_tis,
            &cur_e_tis,
            e_busy_s,
        )
        .unwrap_or_else(|| CpuTopology::avg_cur_freq_ratio(&self.topology.e_freq_paths, 0.55));
        let p_freq_ratio = active_freq_ratio_from_tis(
            &self.topology.p_time_in_state,
            &self.prev_p_tis,
            &cur_p_tis,
            p_busy_s,
        )
        .unwrap_or_else(|| CpuTopology::avg_cur_freq_ratio(&self.topology.p_freq_paths, 0.55));
        self.prev_e_tis = cur_e_tis;
        self.prev_p_tis = cur_p_tis;

        // 5. Update adaptive idle floors when system compute activity is quiet
        let total_cpu_busy_ns = self
            .window_kernel_e_busy_ns
            .saturating_add(self.window_kernel_p_busy_ns);
        let cpu_capacity_ns = wall_ns
            .saturating_mul(self.topology.num_cpus() as u64)
            .max(1);
        let cpu_busy_frac = total_cpu_busy_ns as f64 / cpu_capacity_ns as f64;

        let sum_drm_gpu_ns: u64 = self.window_procs.values().map(|p| p.gpu_ns).sum();
        let gpu_busy_ns = agx_busy_delta_ns.unwrap_or(sum_drm_gpu_ns);
        let gpu_busy_frac = (gpu_busy_ns as f64 / wall_ns.max(1) as f64).clamp(0.0, 1.0);

        if let Some(gpu_w) = avg_rails.gpu_w {
            if gpu_busy_frac < 0.005 {
                self.gpu_idle_floor_w = Some(update_idle_floor(self.gpu_idle_floor_w, gpu_w));
            }
        }
        let gpu_idle_w = self.gpu_idle_floor_w.unwrap_or(0.055);

        if let Some(soc_w) = avg_rails.smc_soc_w {
            // Subtract estimated active DVFS/rail compute so `soc_idle_floor_w` tracks
            // true 0%-load static SoC leakage (~0.50-0.65W on M1), not active background apps!
            let est_e_w = dvfs_e_cluster_watts(e_busy_s / wall_s.max(0.05), e_freq_ratio)
                .max(avg_rails.smc_e_w.unwrap_or(0.0));
            let est_p_w = dvfs_p_cluster_watts(p_busy_s / wall_s.max(0.05), p_freq_ratio)
                .max(avg_rails.smc_p_w.unwrap_or(0.0));
            let est_gpu_w = avg_rails
                .gpu_w
                .map(|g| (g - gpu_idle_w).max(0.0))
                .unwrap_or(0.0);
            let static_soc_est = (soc_w - (est_e_w + est_p_w + est_gpu_w)).clamp(0.35, 0.90);
            if cpu_busy_frac < 0.04 && gpu_busy_frac < 0.03 {
                self.soc_idle_floor_w =
                    Some(update_idle_floor(self.soc_idle_floor_w, static_soc_est));
            } else if self.soc_idle_floor_w.is_none() {
                self.soc_idle_floor_w = Some(static_soc_est);
            }
        }

        if avg_rails.smc_soc_w.is_none() && avg_rails.rapl_pkg_w.is_none() {
            if let Some(bat_w) = avg_rails.bat_discharging_w {
                let bl_w = avg_rails.backlight_w.unwrap_or(1.5);
                let non_bl = (bat_w - bl_w).max(0.4);
                if cpu_busy_frac < 0.03 && gpu_busy_frac < 0.02 {
                    self.generic_idle_floor_w =
                        Some(update_idle_floor(self.generic_idle_floor_w, non_bl));
                }
            }
        }

        // 6. Compute domain power budgets & attribute to processes + app groups
        let procs_vec: Vec<WindowProcAccum> = self.window_procs.values().cloned().collect();
        let e_freq_scale = CpuTopology::freq_power_scale(&self.topology.e_freq_paths);
        let p_freq_scale = CpuTopology::freq_power_scale(&self.topology.p_freq_paths);

        let result = compute_attribution(
            &procs_vec,
            &live_tree,
            AttributionInputs {
                wall_s,
                wall_ns,
                irq_ns: self.window_irq_ns,
                kernel_e_busy_ns: self.window_kernel_e_busy_ns,
                kernel_p_busy_ns: self.window_kernel_p_busy_ns,
                agx_busy_delta_ns,
                rails: avg_rails,
                soc_idle_floor_w: self.soc_idle_floor_w.unwrap_or(0.58),
                gpu_idle_floor_w: gpu_idle_w,
                generic_idle_floor_w: self.generic_idle_floor_w,
                e_freq_ratio,
                p_freq_ratio,
                e_core_weight: self.topology.e_core_weight * e_freq_scale,
                p_core_weight: self.topology.p_core_weight * p_freq_scale,
                gpu_telemetry_present: self.sensors.has_gpu_telemetry() || sum_drm_gpu_ns > 0,
            },
        );

        self.last_app_entries = result.app_entries;
        self.last_pid_entries = result.pid_entries;
        self.last_breakdown = result.breakdown;

        self.reset_window(now);
    }

    fn reset_window(&mut self, now: Instant) {
        self.window_started_at = now;
        self.window_irq_ns = 0;
        self.window_kernel_e_busy_ns = 0;
        self.window_kernel_p_busy_ns = 0;
        self.window_procs.clear();
        self.window_captured_exited_child_ns.clear();
    }

    fn collect_drm_client_deltas(&mut self, rescan_all: bool) -> HashMap<u32, u64> {
        if rescan_all {
            self.cached_drm_fds.clear();
            self.drm_scanned_pids.clear();
        }
        let my_uid = self.my_uid;
        let to_scan: Vec<u32> = self
            .prev_procs
            .iter()
            .filter(|(&pid, p)| !p.is_kernel_thread && !self.drm_scanned_pids.contains(&pid))
            .map(|(&pid, _)| pid)
            .collect();
        for pid in to_scan {
            self.drm_scanned_pids.insert(pid);
            if my_uid != 0 {
                let Ok(meta) = fs::metadata(format!("/proc/{pid}")) else {
                    continue;
                };
                if meta.uid() != my_uid {
                    continue;
                }
            }
            let fd_dir = format!("/proc/{pid}/fd");
            let Ok(entries) = fs::read_dir(&fd_dir) else {
                continue;
            };
            let mut drm_fds = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                let is_drm = fs::read_link(&path)
                    .map(|t| t.to_string_lossy().starts_with("/dev/dri/"))
                    .unwrap_or_else(|_| {
                        fs::metadata(&path)
                            .map(|m| major_dev(m.rdev()) == DRM_MAJOR)
                            .unwrap_or(false)
                    });
                if is_drm {
                    drm_fds.push(entry.file_name().to_string_lossy().to_string());
                }
            }
            if !drm_fds.is_empty() {
                self.cached_drm_fds.insert(pid, drm_fds);
            }
        }

        // Map unique `(drm-driver, drm-client-id)` -> `(owner_pid, total_engine_ns)`
        // Deduplicating by client-id avoids 2x-4x overcounting from dup'd FDs.
        let mut cur_clients: HashMap<DrmClientKey, (u32, u64)> = HashMap::new();
        for (&pid, fds) in &self.cached_drm_fds {
            for fd in fds {
                let fdinfo_path = format!("/proc/{pid}/fdinfo/{fd}");
                let Ok(contents) = fs::read_to_string(&fdinfo_path) else {
                    continue;
                };
                if let Some((client_key, engine_ns)) = parse_drm_fdinfo(&contents) {
                    cur_clients
                        .entry(client_key)
                        .and_modify(|(owner_pid, max_ns)| {
                            if pid < *owner_pid {
                                *owner_pid = pid;
                            }
                            if engine_ns > *max_ns {
                                *max_ns = engine_ns;
                            }
                        })
                        .or_insert((pid, engine_ns));
                }
            }
        }

        let mut pid_deltas: HashMap<u32, u64> = HashMap::new();
        for (client_key, &(owner_pid, cur_ns)) in &cur_clients {
            if let Some(&prev_ns) = self.prev_drm_clients.get(client_key) {
                let delta = cur_ns.saturating_sub(prev_ns);
                if delta > 0 {
                    *pid_deltas.entry(owner_pid).or_insert(0) += delta;
                }
            }
        }

        self.prev_drm_clients = cur_clients
            .into_iter()
            .map(|(k, (_, ns))| (k, ns))
            .collect();
        pid_deltas
    }

    fn collect_io_deltas(&mut self) -> HashMap<ProcKey, (u64, u64)> {
        let mut out = HashMap::new();
        let my_uid = self.my_uid;
        // On priming (`window_procs` empty), seed owned non-kernel processes; on normal
        // ticks, only processes that executed >0 CPU ns in this window could have issued I/O!
        let keys: Vec<ProcKey> = if self.prev_io_bytes.is_empty() {
            self.prev_procs
                .values()
                .filter(|p| !p.is_kernel_thread)
                .map(|p| p.key)
                .collect()
        } else {
            self.window_procs
                .iter()
                .filter(|(_, p)| !p.is_kernel_thread && !p.exited)
                .map(|(&k, _)| k)
                .collect()
        };
        for key in keys {
            if my_uid != 0 && !self.prev_io_bytes.contains_key(&key) {
                let Ok(meta) = fs::metadata(format!("/proc/{}", key.pid)) else {
                    continue;
                };
                if meta.uid() != my_uid {
                    continue;
                }
            }
            let io_path = format!("/proc/{}/io", key.pid);
            let Ok(contents) = fs::read_to_string(&io_path) else {
                continue;
            };
            let (rb, wb) = parse_proc_io(&contents);
            if let Some(&(prev_r, prev_w)) = self.prev_io_bytes.get(&key) {
                let dr = rb.saturating_sub(prev_r);
                let dw = wb.saturating_sub(prev_w);
                if dr > 0 || dw > 0 {
                    out.insert(key, (dr, dw));
                }
            }
            self.prev_io_bytes.insert(key, (rb, wb));
        }
        out
    }
}

// ── Attribution Math & Grouping (Pure, Deterministic, Unit-Testable) ────────

pub struct AttributionInputs {
    pub wall_s: f64,
    pub wall_ns: u64,
    pub irq_ns: u64,
    pub kernel_e_busy_ns: u64,
    pub kernel_p_busy_ns: u64,
    pub agx_busy_delta_ns: Option<u64>,
    pub rails: AveragedRails,
    pub soc_idle_floor_w: f64,
    pub gpu_idle_floor_w: f64,
    pub generic_idle_floor_w: Option<f64>,
    pub e_freq_ratio: f64,
    pub p_freq_ratio: f64,
    pub e_core_weight: f64,
    pub p_core_weight: f64,
    pub gpu_telemetry_present: bool,
}

pub struct AttributionOutput {
    pub app_entries: Vec<ProcRow>,
    pub pid_entries: Vec<ProcRow>,
    pub breakdown: PowerBreakdown,
}

#[derive(Clone, Debug)]
struct AttributedProc {
    pid: u32,
    ppid: u32,
    name: String,
    is_kernel_thread: bool,
    cpu_pct: f64,
    gpu_pct: f64,
    power_w: Option<f64>,
}

struct DomainBudgets {
    source: PowerSourceKind,
    total_w: Option<f64>,
    e_cpu_w: Option<f64>,
    p_cpu_w: Option<f64>,
    gpu_w: Option<f64>,
    io_headroom_w: f64,
    has_direct_compute_rails: bool,
}

fn dvfs_e_cluster_watts(active_e_cores: f64, freq_ratio: f64) -> f64 {
    if active_e_cores <= 0.0 {
        return 0.0;
    }
    let r = freq_ratio.clamp(0.18, 1.15);
    active_e_cores * (0.09 + 0.44 * r.powf(2.4))
}

fn dvfs_p_cluster_watts(active_p_cores: f64, freq_ratio: f64) -> f64 {
    if active_p_cores <= 0.0 {
        return 0.0;
    }
    let r = freq_ratio.clamp(0.15, 1.15);
    active_p_cores * (0.52 + 4.15 * r.powf(2.3))
}

fn resolve_domain_budgets(
    inp: &AttributionInputs,
    sum_e_ns: u64,
    sum_p_ns: u64,
    sum_gpu_ns: u64,
) -> DomainBudgets {
    let r = &inp.rails;
    let total_source = if let Some(bat_w) = r.bat_discharging_w.filter(|&w| w > 0.01) {
        (PowerSourceKind::Battery, Some(bat_w))
    } else if let Some(sys_w) = r.smc_system_w.filter(|&w| w > 0.01) {
        (PowerSourceKind::SmcSystem, Some(sys_w))
    } else if let Some(soc_w) = r.smc_soc_w.filter(|&w| w > 0.01) {
        (PowerSourceKind::SocPackage, Some(soc_w))
    } else if let Some(pkg_w) = r.rapl_pkg_w.filter(|&w| w > 0.01) {
        (PowerSourceKind::RaplPackage, Some(pkg_w))
    } else {
        (PowerSourceKind::Unavailable, None)
    };

    let (source, total_w) = total_source;
    let Some(total_budget_w) = total_w else {
        return DomainBudgets {
            source: PowerSourceKind::Unavailable,
            total_w: None,
            e_cpu_w: None,
            p_cpu_w: None,
            gpu_w: None,
            io_headroom_w: 0.0,
            has_direct_compute_rails: false,
        };
    };

    let wall_ns_f = inp.wall_ns.max(1) as f64;
    let active_e_cores = inp.kernel_e_busy_ns.max(sum_e_ns) as f64 / wall_ns_f;
    let active_p_cores = inp.kernel_p_busy_ns.max(sum_p_ns) as f64 / wall_ns_f;
    let gpu_any_activity = inp.agx_busy_delta_ns.unwrap_or(0) > 0 || sum_gpu_ns > 0;

    // Tier 1: Asahi Apple Silicon SMC (`SoC PMVC` / `Heatpipe Power` + optional per-cluster
    // rails on M1/M2 Air & M1 Pro + AGX GPU + DVFS dead-zone & Pro/Max/M3 fusion)
    if r.smc_soc_w.is_some() || r.smc_e_w.is_some() || r.smc_p_w.is_some() {
        let gpu_direct = if gpu_any_activity {
            r.gpu_w
                .map(|g| (g - inp.gpu_idle_floor_w).max(0.0))
                .unwrap_or(0.0)
        } else {
            0.0
        };
        let e_dvfs = dvfs_e_cluster_watts(active_e_cores, inp.e_freq_ratio);
        let p_dvfs = dvfs_p_cluster_watts(active_p_cores, inp.p_freq_ratio);

        let (e_eff, p_eff, gpu_eff) = if r.smc_e_w.is_some() && r.smc_p_w.is_some() {
            let raw_e = r.smc_e_w.unwrap_or(0.0).max(0.0);
            let raw_p = r.smc_p_w.unwrap_or(0.0).max(0.0);

            // Compensate SMC current-shunt low-end zero-offset when above dead-zone,
            // and blend smoothly into frequency-calibrated DVFS power when inside the
            // `0 µW` ADC dead-zone (<0.12W E-cluster, <0.22W P-cluster).
            let e_shunt = if raw_e > 0.01 {
                raw_e + 0.075 * (active_e_cores / 0.25).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let p_shunt = if raw_p > 0.02 {
                raw_p + 0.16 * (active_p_cores / 0.25).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let direct_sum = e_shunt + p_shunt + gpu_direct;
            let uncore_mult = if let Some(soc_w) = r.smc_soc_w {
                let soc_dyn = (soc_w - inp.soc_idle_floor_w).max(direct_sum);
                if direct_sum > 0.08 {
                    (soc_dyn / direct_sum).clamp(1.0, 2.05)
                } else {
                    1.35
                }
            } else {
                1.35
            };

            let e_smc_eff = e_shunt * uncore_mult;
            let p_smc_eff = p_shunt * uncore_mult;
            let gpu_eff = gpu_direct * uncore_mult.min(1.55);

            let e_blend = (raw_e / 0.12).clamp(0.0, 1.0);
            let p_blend = (raw_p / 0.22).clamp(0.0, 1.0);

            let mut e_eff = (1.0 - e_blend) * e_dvfs + e_blend * e_smc_eff;
            let mut p_eff = (1.0 - p_blend) * p_dvfs + p_blend * p_smc_eff;

            if let Some(soc_w) = r.smc_soc_w {
                if e_blend < 0.99 || p_blend < 0.99 {
                    let max_soc_compute = ((soc_w - inp.soc_idle_floor_w).max(0.08) * 1.08)
                        .max(e_smc_eff + p_smc_eff + gpu_eff);
                    let cpu_room = (max_soc_compute - gpu_eff).max(0.04);
                    let cpu_sum = e_eff + p_eff;
                    if cpu_sum > cpu_room && cpu_sum > 0.0 {
                        let scale = cpu_room / cpu_sum;
                        e_eff *= scale;
                        p_eff *= scale;
                    }
                }
            }
            (e_eff, p_eff, gpu_eff)
        } else {
            // Models without per-cluster SMC rails (e.g. M1 MBP 13" j293, M1 Pro/Max j314/j316,
            // M2 Pro/Max j414/j416, M3/Pro/Max j504/j514) expose `Heatpipe Power` (`PHPC`) +
            // `Total System Power` (`PSTR`) + `agx_stats`. Split measured SoC CPU power across
            // E/P clusters using `time_in_state` DVFS weights, bounded against thermal lag.
            let gpu_eff = gpu_direct * 1.35;
            let soc_w = r.smc_soc_w.unwrap_or(0.0);
            let soc_compute = ((soc_w - inp.soc_idle_floor_w).max(0.0) * 1.06).max(gpu_eff);
            let measured_cpu_w = (soc_compute - gpu_eff).max(0.0);

            if let Some(raw_e) = r.smc_e_w {
                // M1 Pro (`t6000-j314s`) exposes E-cluster rail + Heatpipe Power, no P-cluster rail
                let e_shunt = if raw_e > 0.01 {
                    (raw_e + 0.075 * (active_e_cores / 0.25).clamp(0.0, 1.0)) * 1.35
                } else {
                    0.0
                };
                let e_blend = (raw_e / 0.12).clamp(0.0, 1.0);
                let e_eff =
                    ((1.0 - e_blend) * e_dvfs + e_blend * e_shunt).min(measured_cpu_w.max(e_dvfs));
                let p_eff = (measured_cpu_w - e_eff).max(0.0).min(p_dvfs * 1.45);
                (e_eff, p_eff, gpu_eff)
            } else {
                let dvfs_sum = e_dvfs + p_dvfs;
                let cpu_w = measured_cpu_w.min(dvfs_sum * 1.45);
                if dvfs_sum > 0.0 {
                    (
                        cpu_w * (e_dvfs / dvfs_sum),
                        cpu_w * (p_dvfs / dvfs_sum),
                        gpu_eff,
                    )
                } else {
                    (0.0, 0.0, gpu_eff)
                }
            }
        };

        let io_headroom_w = if let Some(soc_w) = r.smc_soc_w {
            let bl = r.backlight_w.unwrap_or(1.0);
            (total_budget_w - soc_w - bl * 0.5).max(0.0)
        } else {
            (total_budget_w * 0.15).max(0.0)
        };

        return DomainBudgets {
            source,
            total_w: Some(total_budget_w),
            e_cpu_w: Some(e_eff),
            p_cpu_w: Some(p_eff),
            gpu_w: Some(gpu_eff),
            io_headroom_w,
            has_direct_compute_rails: true,
        };
    }

    // Tier 2: Intel / AMD RAPL hardware package/core/uncore energy counters
    if let Some(pkg_w) = r.rapl_pkg_w {
        let gpu_w = r
            .rapl_uncore_w
            .or_else(|| {
                r.gpu_w.map(|g| {
                    if gpu_any_activity {
                        (g - inp.gpu_idle_floor_w).max(0.0)
                    } else {
                        0.0
                    }
                })
            })
            .unwrap_or(0.0);
        let cpu_total_w = r
            .rapl_core_w
            .unwrap_or_else(|| (pkg_w - gpu_w - 0.6).max(0.0));
        let (e_w, p_w) = split_weighted_cpu_budget(
            cpu_total_w,
            inp.kernel_e_busy_ns.max(sum_e_ns),
            inp.kernel_p_busy_ns.max(sum_p_ns),
            inp.e_core_weight,
            inp.p_core_weight,
        );
        return DomainBudgets {
            source,
            total_w: Some(total_budget_w),
            e_cpu_w: Some(e_w),
            p_cpu_w: Some(p_w),
            gpu_w: Some(gpu_w),
            io_headroom_w: (total_budget_w - pkg_w).max(0.0),
            has_direct_compute_rails: true,
        };
    }

    // Tier 3: Generic battery-only Linux fallback (subtract backlight + static idle
    // floor, then weight dynamic power by active CPU cluster capacity*freq^2)
    let bl_w = r.backlight_w.unwrap_or(1.4).min(total_budget_w * 0.55);
    let non_bl = (total_budget_w - bl_w).max(0.0);
    let static_idle = inp
        .generic_idle_floor_w
        .unwrap_or_else(|| (non_bl * 0.35).clamp(0.6, 2.5))
        .min(non_bl * 0.85);
    let dynamic_pool_w = (non_bl - static_idle).max(0.0);

    let gpu_direct = if gpu_any_activity {
        r.gpu_w
            .map(|g| (g - inp.gpu_idle_floor_w).max(0.0))
            .unwrap_or(0.0)
            .min(dynamic_pool_w)
    } else {
        0.0
    };
    let cpu_pool_w = (dynamic_pool_w - gpu_direct).max(0.0);

    let e_busy = inp.kernel_e_busy_ns.max(sum_e_ns);
    let p_busy = inp.kernel_p_busy_ns.max(sum_p_ns);
    // Scale generic pool by actual active CPU utilization so 1% CPU at elevated
    // battery draw doesn't claim 100% of dynamic_pool_w.
    let eff_core_s = (e_busy as f64 * inp.e_core_weight + p_busy as f64 * inp.p_core_weight)
        / inp.wall_ns.max(1) as f64;
    let active_fraction = (eff_core_s / (eff_core_s + 0.35)).clamp(0.0, 1.0);
    let active_cpu_w = cpu_pool_w * active_fraction;

    let (e_w, p_w) = split_weighted_cpu_budget(
        active_cpu_w,
        e_busy,
        p_busy,
        inp.e_core_weight,
        inp.p_core_weight,
    );

    DomainBudgets {
        source,
        total_w: Some(total_budget_w),
        e_cpu_w: Some(e_w),
        p_cpu_w: Some(p_w),
        gpu_w: Some(gpu_direct),
        io_headroom_w: (dynamic_pool_w - active_cpu_w - gpu_direct).max(0.0),
        has_direct_compute_rails: false,
    }
}

fn split_weighted_cpu_budget(
    cpu_budget_w: f64,
    e_busy_ns: u64,
    p_busy_ns: u64,
    e_weight: f64,
    p_weight: f64,
) -> (f64, f64) {
    let ew = e_busy_ns as f64 * e_weight;
    let pw = p_busy_ns as f64 * p_weight;
    let denom = ew + pw;
    if denom <= 0.0 {
        (0.0, 0.0)
    } else {
        (cpu_budget_w * (ew / denom), cpu_budget_w * (pw / denom))
    }
}

fn compute_attribution(
    procs: &[WindowProcAccum],
    live_tree: &HashMap<u32, (u32, String, ProcKey)>,
    inp: AttributionInputs,
) -> AttributionOutput {
    let wall_ns = inp.wall_ns.max(1);
    let wall_ns_f = wall_ns as f64;

    let sum_e_ns: u64 = procs.iter().map(|p| p.e_ns).sum();
    let sum_p_ns: u64 = procs.iter().map(|p| p.p_ns).sum();
    let sum_gpu_ns: u64 = procs.iter().map(|p| p.gpu_ns).sum();

    let budgets = resolve_domain_budgets(&inp, sum_e_ns, sum_p_ns, sum_gpu_ns);

    let denom_e = inp.kernel_e_busy_ns.max(sum_e_ns).max(1) as f64;
    let denom_p = inp.kernel_p_busy_ns.max(sum_p_ns).max(1) as f64;

    let agx_busy = inp.agx_busy_delta_ns.unwrap_or(sum_gpu_ns);
    let denom_gpu = agx_busy.max(sum_gpu_ns).max(1) as f64;
    let overall_gpu_busy_frac = (agx_busy.min(wall_ns) as f64 / wall_ns_f).clamp(0.0, 1.0);

    // Raw NVMe block-I/O power estimates, scaled down if exceeding non-SoC headroom
    let raw_io_powers: Vec<f64> = procs
        .iter()
        .map(|p| {
            let energy_j = p.io_read_bytes as f64 * NVME_READ_J_PER_BYTE
                + p.io_write_bytes as f64 * NVME_WRITE_J_PER_BYTE;
            energy_j / inp.wall_s.max(0.05)
        })
        .collect();
    let raw_io_sum: f64 = raw_io_powers.iter().sum();
    let io_scale = if raw_io_sum > budgets.io_headroom_w && raw_io_sum > 0.0 {
        budgets.io_headroom_w / raw_io_sum
    } else {
        1.0
    };

    let mut attributed_procs = Vec::new();
    let mut sum_proc_cpu_w = 0.0;
    let mut sum_proc_gpu_w = 0.0;

    for (proc_acc, &raw_io_w) in procs.iter().zip(raw_io_powers.iter()) {
        let total_cpu_ns = proc_acc.e_ns.saturating_add(proc_acc.p_ns);
        if total_cpu_ns == 0 && proc_acc.gpu_ns == 0 && raw_io_w < 1e-5 {
            continue;
        }

        let cpu_pct = (total_cpu_ns as f64 / wall_ns_f) * 100.0;
        let gpu_pct = if proc_acc.gpu_ns > 0 {
            (proc_acc.gpu_ns as f64 / denom_gpu) * overall_gpu_busy_frac * 100.0
        } else {
            0.0
        };

        let power_w = if budgets.total_w.is_some() {
            let e_cores = proc_acc.e_ns as f64 / wall_ns_f;
            let p_cores = proc_acc.p_ns as f64 / wall_ns_f;

            let e_w = budgets
                .e_cpu_w
                .map(|bw| {
                    ((proc_acc.e_ns as f64 / denom_e) * bw).min(e_cores * MAX_WATTS_PER_E_CORE)
                })
                .unwrap_or(0.0);
            let p_w = budgets
                .p_cpu_w
                .map(|bw| {
                    ((proc_acc.p_ns as f64 / denom_p) * bw).min(p_cores * MAX_WATTS_PER_P_CORE)
                })
                .unwrap_or(0.0);
            let g_w = budgets
                .gpu_w
                .map(|bw| {
                    ((proc_acc.gpu_ns as f64 / denom_gpu) * bw)
                        .min((gpu_pct / 100.0) * MAX_WATTS_FULL_GPU)
                })
                .unwrap_or(0.0);
            let io_w = raw_io_w * io_scale;

            sum_proc_cpu_w += e_w + p_w;
            sum_proc_gpu_w += g_w;
            Some(e_w + p_w + g_w + io_w)
        } else {
            None
        };

        attributed_procs.push(AttributedProc {
            pid: proc_acc.pid,
            ppid: proc_acc.ppid,
            name: proc_acc.name.clone(),
            is_kernel_thread: proc_acc.is_kernel_thread,
            cpu_pct,
            gpu_pct,
            power_w,
        });
    }

    // Reconcile against total system budget
    let effective_total_w = if let Some(mut total_w) = budgets.total_w {
        let sum_all: f64 = attributed_procs.iter().filter_map(|p| p.power_w).sum();
        if sum_all > total_w {
            if budgets.has_direct_compute_rails {
                // Keep direct hardware-measured rail draw intact if battery fuel gauge lags
                total_w = sum_all;
            } else if sum_all > 0.0 {
                let scale = total_w / sum_all;
                for p in &mut attributed_procs {
                    if let Some(ref mut w) = p.power_w {
                        *w *= scale;
                    }
                }
                sum_proc_cpu_w *= scale;
                sum_proc_gpu_w *= scale;
            }
        }
        Some(total_w)
    } else {
        None
    };

    // Build full parent map (combining live_tree + any exited procs in window)
    let mut parent_map: HashMap<u32, (u32, String)> = live_tree
        .iter()
        .map(|(&pid, (ppid, name, _))| (pid, (*ppid, name.clone())))
        .collect();
    for p in &attributed_procs {
        parent_map
            .entry(p.pid)
            .or_insert_with(|| (p.ppid, p.name.clone()));
    }

    let active_processes = attributed_procs.len();
    let active_user_processes = attributed_procs
        .iter()
        .filter(|p| !p.is_kernel_thread)
        .count();

    // Build sorted PID entries (includes kernel threads for low-level PID inspection)
    let mut pid_entries: Vec<ProcRow> = attributed_procs
        .iter()
        .map(|p| ProcRow {
            pid: p.pid,
            proc_count: 1,
            name: p.name.clone(),
            cpu_pct: p.cpu_pct,
            gpu_pct: p.gpu_pct,
            est_power_w: p.power_w,
            kind: RowKind::Normal,
        })
        .collect();
    sort_proc_entries(&mut pid_entries);

    // Build sorted App-grouped entries (excludes kernel threads like `kworker/*` and `irq/*`,
    // folding kernel/IRQ power cleanly into `System / display & hardware`).
    let mut app_groups: HashMap<String, ProcRow> = HashMap::new();
    for p in attributed_procs.iter().filter(|p| !p.is_kernel_thread) {
        let (root_pid, app_name) = resolve_app_root(p.pid, &p.name, &parent_map);
        let entry = app_groups
            .entry(app_name.clone())
            .or_insert_with(|| ProcRow {
                pid: root_pid,
                proc_count: 0,
                name: app_name,
                cpu_pct: 0.0,
                gpu_pct: 0.0,
                est_power_w: effective_total_w.map(|_| 0.0),
                kind: RowKind::Normal,
            });
        if root_pid < entry.pid {
            entry.pid = root_pid;
        }
        entry.proc_count += 1;
        entry.cpu_pct += p.cpu_pct;
        entry.gpu_pct += p.gpu_pct;
        if let (Some(ref mut acc_w), Some(pw)) = (&mut entry.est_power_w, p.power_w) {
            *acc_w += pw;
        }
    }
    let active_apps = app_groups.len();
    let mut app_entries: Vec<ProcRow> = app_groups.into_values().collect();

    let hw_cpu_total_w = budgets.e_cpu_w.unwrap_or(0.0) + budgets.p_cpu_w.unwrap_or(0.0);
    let total_cpu_w = hw_cpu_total_w.max(sum_proc_cpu_w);
    let kthread_count = attributed_procs
        .iter()
        .filter(|p| p.is_kernel_thread)
        .count();
    let kthread_cpu_pct: f64 = attributed_procs
        .iter()
        .filter(|p| p.is_kernel_thread)
        .map(|p| p.cpu_pct)
        .sum();
    // Unobserved tasks and sampling skew aren't evidence of kernel work.
    // Apps already include time spent in system calls. Add only IRQ/softIRQ
    // time and observed kernel threads, leaving other residual watts in baseline.
    let kernel_and_irq_cpu_pct = kthread_cpu_pct + inp.irq_ns as f64 * 100.0 / wall_ns_f;
    let user_app_power_sum: f64 = app_entries.iter().filter_map(|r| r.est_power_w).sum();
    let kernel_and_irq_w = effective_total_w.map(|tot| {
        let thread_w: f64 = attributed_procs
            .iter()
            .filter(|p| p.is_kernel_thread)
            .filter_map(|p| p.power_w)
            .sum();
        let busy = inp.kernel_e_busy_ns.saturating_add(inp.kernel_p_busy_ns);
        let irq_w = total_cpu_w * inp.irq_ns.min(busy) as f64 / busy.max(1) as f64;
        (thread_w + irq_w.min((total_cpu_w - sum_proc_cpu_w).max(0.0)))
            .min((tot - user_app_power_sum).max(0.0))
    });
    if kernel_and_irq_cpu_pct >= 0.4 || kernel_and_irq_w.unwrap_or(0.0) >= 0.004 {
        app_entries.push(ProcRow {
            pid: 0,
            proc_count: kthread_count,
            name: "Kernel & interrupts".to_string(),
            cpu_pct: kernel_and_irq_cpu_pct,
            gpu_pct: 0.0,
            est_power_w: kernel_and_irq_w,
            kind: RowKind::KernelRollup,
        });
    }
    sort_proc_entries(&mut app_entries);

    let system_baseline_w = effective_total_w.map(|tot| {
        let sum_entries: f64 = app_entries.iter().filter_map(|p| p.est_power_w).sum();
        (tot - sum_entries).max(0.0)
    });

    let cpu_power_w = effective_total_w.map(|_| total_cpu_w);
    let gpu_power_w = effective_total_w.map(|_| {
        let hw_gpu = budgets.gpu_w.unwrap_or(0.0);
        hw_gpu.max(sum_proc_gpu_w)
    });

    AttributionOutput {
        app_entries,
        pid_entries,
        breakdown: PowerBreakdown {
            source: budgets.source,
            total_power_w: effective_total_w,
            cpu_power_w,
            gpu_power_w,
            system_baseline_w,
            gpu_available: inp.gpu_telemetry_present,
            active_apps,
            active_processes: if active_user_processes > 0 {
                active_user_processes
            } else {
                active_processes
            },
        },
    }
}

fn sort_proc_entries(entries: &mut [ProcRow]) {
    entries.sort_by(|a, b| match (b.est_power_w, a.est_power_w) {
        (Some(bw), Some(aw)) => bw
            .partial_cmp(&aw)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.cpu_pct
                    .partial_cmp(&a.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
        _ => b
            .cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal),
    });
}

/// Slices sorted app/process entries to fit `max_rows` (the exact live height of the
/// table viewport), rolling truncated entries into `Other apps/processes` and placing
/// `System / display & hardware` on the final visible line so it is never clipped.
pub fn build_visible_rows(
    entries: &[ProcRow],
    total_budget_w: Option<f64>,
    max_rows: usize,
    mode: GroupMode,
) -> Vec<ProcRow> {
    let max_rows = max_rows.max(2);
    let other_label = match mode {
        GroupMode::App => "Other apps",
        GroupMode::Process => "Other processes",
    };

    let reserve_sys = usize::from(total_budget_w.is_some());
    let proc_slots = max_rows.saturating_sub(reserve_sys).max(1);

    let mut rows = Vec::with_capacity(max_rows);
    if entries.len() > proc_slots && proc_slots >= 2 {
        let keep = proc_slots - 1;
        rows.extend(entries.iter().take(keep).cloned());
        let tail = &entries[keep..];
        let tail_count: usize = tail.iter().map(|r| r.proc_count).sum();
        let tail_cpu: f64 = tail.iter().map(|r| r.cpu_pct).sum();
        let tail_gpu: f64 = tail.iter().map(|r| r.gpu_pct).sum();
        let tail_power: Option<f64> =
            total_budget_w.map(|_| tail.iter().filter_map(|r| r.est_power_w).sum());
        if tail_cpu >= 0.05 || tail_gpu >= 0.05 || tail_power.unwrap_or(0.0) >= 0.005 {
            rows.push(ProcRow {
                pid: 0,
                proc_count: tail_count,
                name: format!("{other_label} ({})", tail.len()),
                cpu_pct: tail_cpu,
                gpu_pct: tail_gpu,
                est_power_w: tail_power,
                kind: RowKind::OtherRollup,
            });
        } else if let Some(extra) = entries.get(keep).cloned() {
            rows.push(extra);
        }
    } else {
        rows.extend(entries.iter().take(proc_slots).cloned());
    }

    if let Some(tot_w) = total_budget_w {
        let shown_plus_other_w: f64 = rows.iter().filter_map(|r| r.est_power_w).sum();
        let sys_w = (tot_w - shown_plus_other_w).max(0.0);
        if sys_w > 1e-6 {
            rows.push(ProcRow {
                pid: 0,
                proc_count: 0,
                name: "System / display & hardware".to_string(),
                cpu_pct: 0.0,
                gpu_pct: 0.0,
                est_power_w: Some(sys_w),
                kind: RowKind::SystemBaseline,
            });
        }
    }

    rows
}

fn rebalance_cluster_migrations(
    mut deltas: Vec<(ProcKey, u32, String, bool, u64, u64)>,
    kernel_e_busy_ns: u64,
    kernel_p_busy_ns: u64,
    has_efficiency_cores: bool,
) -> Vec<(ProcKey, u32, String, bool, u64, u64)> {
    if !has_efficiency_cores || deltas.is_empty() {
        return deltas;
    }

    let raw_e: u64 = deltas.iter().map(|d| d.4).sum();
    let raw_p: u64 = deltas.iter().map(|d| d.5).sum();

    if raw_p > kernel_p_busy_ns && raw_e < kernel_e_busy_ns && raw_p > 0 {
        let shift = (raw_p - kernel_p_busy_ns).min(kernel_e_busy_ns - raw_e);
        if shift > 0 {
            for item in &mut deltas {
                if item.5 > 0 {
                    let mv = ((item.5 as u128 * shift as u128) / raw_p as u128) as u64;
                    let mv = mv.min(item.5);
                    item.5 -= mv;
                    item.4 += mv;
                }
            }
        }
    } else if raw_e > kernel_e_busy_ns && raw_p < kernel_p_busy_ns && raw_e > 0 {
        let shift = (raw_e - kernel_e_busy_ns).min(kernel_p_busy_ns - raw_p);
        if shift > 0 {
            for item in &mut deltas {
                if item.4 > 0 {
                    let mv = ((item.4 as u128 * shift as u128) / raw_e as u128) as u64;
                    let mv = mv.min(item.4);
                    item.4 -= mv;
                    item.5 += mv;
                }
            }
        }
    }

    deltas
}

// ── App Tree & Name Resolution ──────────────────────────────────────────────

fn resolve_app_root(
    pid: u32,
    name: &str,
    parent_map: &HashMap<u32, (u32, String)>,
) -> (u32, String) {
    let mut cur_pid = pid;
    let mut cur_name = name.to_string();
    let mut visited = 0usize;

    while visited < 32 {
        visited += 1;
        let Some((ppid, _)) = parent_map.get(&cur_pid) else {
            break;
        };
        if *ppid <= 2 || *ppid == cur_pid {
            break;
        }
        let Some((_, parent_name)) = parent_map.get(ppid) else {
            break;
        };
        // Always merge same-named child helpers (e.g. zsh subshell -> zsh,
        // alacritty helper -> alacritty); otherwise stop before session managers,
        // compositors, terminals, and interactive shells so apps launched from a
        // terminal stand on their own.
        if !parent_name.eq_ignore_ascii_case(&cur_name) && is_app_boundary(parent_name) {
            break;
        }
        cur_pid = *ppid;
        cur_name = parent_name.clone();
    }

    (cur_pid, normalize_app_label(&cur_name))
}

fn is_app_boundary(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.starts_with("start-")
        || lower.starts_with("uwsm")
        || matches!(
            lower.as_str(),
            "systemd"
                | "init"
                | "(sd-pam)"
                | "dbus-daemon"
                | "dbus-broker"
                | "dbus-broker-launch"
                | "dbus-run-session"
                | "systemd-inhibit"
                | "setsid"
                | "nohup"
                | "env"
                | "bwrap"
                | "flatpak-spawn"
                | "hyprland"
                | "sway"
                | "niri"
                | "river"
                | "gnome-shell"
                | "kwin_wayland"
                | "kwin_x11"
                | "plasmashell"
                | "xorg"
                | "xwayland"
                | "sddm"
                | "gdm"
                | "greetd"
                | "sshd"
                | "login"
                | "sudo"
                | "doas"
                | "pkexec"
                | "polkitd"
                | "bash"
                | "zsh"
                | "fish"
                | "sh"
                | "dash"
                | "nu"
                | "elvish"
                | "xonsh"
                | "tmux"
                | "tmux: server"
                | "zellij"
                | "screen"
                | "alacritty"
                | "ghostty"
                | "kitty"
                | "foot"
                | "footclient"
                | "wezterm"
                | "wezterm-gui"
                | "konsole"
                | "gnome-terminal-server"
                | "ptyxis"
                | "rio"
                | "walker"
                | "wofi"
                | "rofi"
                | "fuzzel"
                | "tofi"
                | "bemenu"
                | "waybar"
                | "quickshell"
                | "dockerd"
                | "containerd"
                | "containerd-shim"
                | "containerd-shim-runc-v2"
        )
}

fn normalize_app_label(name: &str) -> String {
    let trimmed = name.trim();
    // Strip common wrapper suffixes like `-bin` or `.real`
    let cleaned = trimmed
        .strip_suffix("-bin")
        .or_else(|| trimmed.strip_suffix(".bin"))
        .or_else(|| trimmed.strip_suffix(".real"))
        .unwrap_or(trimmed);
    cleaned.chars().take(26).collect()
}

fn resolve_process_name(pid: u32, comm_fallback: &str) -> String {
    // 1. Check /proc/<pid>/cmdline for clean binary / app name (avoids 15-char TASK_COMM_LEN truncation)
    if let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) {
        if !raw.is_empty() {
            let args: Vec<&str> = raw
                .split(|&b| b == 0)
                .filter_map(|s| std::str::from_utf8(s).ok())
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(&arg0) = args.first() {
                // Skip synthetic Chromium/Electron `/proc/self/exe` argv[0] -> inspect `/proc/<pid>/exe`
                if arg0 != "/proc/self/exe" {
                    let base = basename_clean(arg0);
                    if is_generic_runtime(&base) {
                        if let Some(app) = extract_app_from_runtime_args(&base, &args[1..]) {
                            return app;
                        }
                    }
                    if !base.is_empty() && !base.starts_with('-') {
                        return normalize_app_label(&base);
                    }
                }
            }
        }
    }

    // 2. Check /proc/<pid>/exe symlink basename
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if let Some(fname) = exe.file_name().and_then(|s| s.to_str()) {
            let stripped = fname.strip_suffix(" (deleted)").unwrap_or(fname);
            if !stripped.is_empty() && !is_generic_runtime(stripped) {
                return normalize_app_label(stripped);
            }
        }
    }

    normalize_app_label(comm_fallback)
}

fn basename_clean(arg0: &str) -> String {
    // Some processes set argv[0] to e.g. `sshd: user [priv]` or `-zsh`
    let token = arg0.split_whitespace().next().unwrap_or(arg0);
    let token = token.trim_start_matches('-');
    Path::new(token)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(token)
        .to_string()
}

fn is_generic_runtime(base: &str) -> bool {
    let lower = base.to_ascii_lowercase();
    lower == "electron"
        || lower.starts_with("electron") && lower[8..].chars().all(|c| c.is_ascii_digit())
        || matches!(
            lower.as_str(),
            "python" | "python3" | "node" | "nodejs" | "bun" | "deno" | "java"
        )
}

fn extract_app_from_runtime_args(runtime: &str, args: &[&str]) -> Option<String> {
    let lower_rt = runtime.to_ascii_lowercase();
    for &arg in args {
        if arg.starts_with('-') {
            if let Some(app_path) = arg.strip_prefix("--app=") {
                if let Some(name) = app_name_from_asar_or_dir(app_path) {
                    return Some(name);
                }
            }
            continue;
        }
        if lower_rt.starts_with("electron") {
            if let Some(name) = app_name_from_asar_or_dir(arg) {
                return Some(name);
            }
        } else if arg.contains('/')
            || arg.ends_with(".py")
            || arg.ends_with(".js")
            || arg.ends_with(".mjs")
        {
            if let Some(fname) = Path::new(arg).file_name().and_then(|s| s.to_str()) {
                if !fname.is_empty() && fname != "-c" {
                    return Some(normalize_app_label(&format!("{runtime}:{fname}")));
                }
            }
        }
        break;
    }
    None
}

fn app_name_from_asar_or_dir(path_str: &str) -> Option<String> {
    let p = Path::new(path_str);
    for comp in p.components().rev() {
        let s = comp.as_os_str().to_str()?;
        if s.eq_ignore_ascii_case("app.asar")
            || s.eq_ignore_ascii_case("resources")
            || s.eq_ignore_ascii_case("app")
            || s.eq_ignore_ascii_case("lib")
            || s.eq_ignore_ascii_case("usr")
            || s.eq_ignore_ascii_case("opt")
        {
            continue;
        }
        let stem = s.strip_suffix(".asar").unwrap_or(s);
        if !stem.is_empty() {
            return Some(normalize_app_label(stem));
        }
    }
    None
}

// ── Low-level parsers & helpers ─────────────────────────────────────────────

fn update_idle_floor(prev: Option<f64>, sample: f64) -> f64 {
    match prev {
        None => sample,
        Some(f) if sample < f => f * 0.30 + sample * 0.70,
        Some(f) => f * 0.96 + sample * 0.04,
    }
}

fn read_rapl_watts(
    counter: Option<&RaplCounter>,
    prev_uj: &mut Option<u64>,
    wall_s: f64,
) -> Option<f64> {
    let c = counter?;
    let cur = read_u64_path(&c.energy_uj_path)?;
    let prev = *prev_uj;
    *prev_uj = Some(cur);
    let prev = prev?;
    let delta_uj = if cur >= prev {
        cur - prev
    } else if c.max_range_uj > prev {
        (c.max_range_uj - prev) + cur
    } else {
        return None;
    };
    Some((delta_uj as f64 / 1_000_000.0) / wall_s.max(0.05))
}

fn read_per_cpu_stat() -> Vec<CpuTickPair> {
    let Ok(data) = fs::read_to_string("/proc/stat") else {
        return Vec::new();
    };
    parse_cpu_ticks(&data)
}

fn parse_cpu_ticks(data: &str) -> Vec<CpuTickPair> {
    let mut out = Vec::new();
    for line in data.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        // The aggregate line starts with whitespace, not a CPU number.
        if !rest.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let mut parts = rest.split_whitespace();
        let Some(id_str) = parts.next() else {
            continue;
        };
        if id_str.is_empty() || !id_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(cpu_id) = id_str.parse::<usize>() else {
            continue;
        };
        let vals: Vec<u64> = parts.filter_map(|s| s.parse::<u64>().ok()).collect();
        // Fields: 0=user, 1=nice, 2=system, 3=idle, 4=iowait, 5=irq, 6=softirq, 7=steal
        let total: u64 = vals.iter().take(8).sum();
        let idle = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
        let busy = total.saturating_sub(idle);
        if out.len() <= cpu_id {
            out.resize(cpu_id + 1, CpuTickPair::default());
        }
        out[cpu_id] = CpuTickPair {
            busy,
            irq: vals.iter().skip(5).take(2).sum(),
            online: true,
        };
    }
    out
}

fn read_schedstat_ns(path: &str) -> Option<u64> {
    let data = fs::read_to_string(path).ok()?;
    data.split_whitespace().next()?.parse().ok()
}

fn read_parsed_stat(path: &str) -> Option<ParsedStat> {
    let data = fs::read_to_string(path).ok()?;
    parse_proc_stat_str(&data)
}

fn parse_proc_stat_str(data: &str) -> Option<ParsedStat> {
    let start = data.find('(')?;
    let end = data.rfind(')')?;
    if end < start + 1 || data.len() < end + 2 {
        return None;
    }
    let comm = data[start + 1..end].to_string();
    let fields: Vec<&str> = data[end + 2..].split_whitespace().collect();
    // fields[0] is state (field 3 in `man 5 proc`)
    let ppid: u32 = fields.get(1)?.parse().ok()?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    let cutime: u64 = fields.get(13)?.parse().unwrap_or(0);
    let cstime: u64 = fields.get(14)?.parse().unwrap_or(0);
    let num_threads: u32 = fields.get(17)?.parse().unwrap_or(1);
    let starttime: u64 = fields.get(19)?.parse().ok()?;
    let processor: usize = fields.get(36).and_then(|s| s.parse().ok()).unwrap_or(0);

    Some(ParsedStat {
        comm,
        ppid,
        utime,
        stime,
        cutime,
        cstime,
        num_threads,
        starttime,
        processor,
    })
}

fn read_task_processor(path: &str) -> Option<usize> {
    let data = fs::read_to_string(path).ok()?;
    let end = data.rfind(')')?;
    if data.len() < end + 2 {
        return None;
    }
    data[end + 2..]
        .split_whitespace()
        .nth(36)
        .and_then(|s| s.parse().ok())
}

fn parse_drm_fdinfo(contents: &str) -> Option<(DrmClientKey, u64)> {
    let mut driver: Option<String> = None;
    let mut client_id: Option<u64> = None;
    let mut engine_ns = 0u64;
    let mut found_engine = false;

    for line in contents.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key == "drm-driver" {
            driver = Some(val.to_string());
        } else if key == "drm-client-id" {
            client_id = val.parse().ok();
        } else if key.starts_with("drm-engine-") && !key.ends_with("-capacity") {
            if let Some(ns_str) = val.split_whitespace().next() {
                if let Ok(ns) = ns_str.parse::<u64>() {
                    engine_ns = engine_ns.saturating_add(ns);
                    found_engine = true;
                }
            }
        }
    }

    if !found_engine {
        return None;
    }
    Some((
        DrmClientKey {
            driver: driver.unwrap_or_else(|| "drm".to_string()),
            client_id: client_id?,
        },
        engine_ns,
    ))
}

fn parse_proc_io(contents: &str) -> (u64, u64) {
    let mut rb = 0u64;
    let mut wb = 0u64;
    let mut cancelled = 0u64;
    for line in contents.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim() {
            "read_bytes" => rb = v.trim().parse().unwrap_or(0),
            "write_bytes" => wb = v.trim().parse().unwrap_or(0),
            "cancelled_write_bytes" => cancelled = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    (rb, wb.saturating_sub(cancelled))
}

fn major_dev(rdev: u64) -> u64 {
    ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff)
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn read_u64_path(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn read_i64_path(path: &Path) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn topology_read_tis(paths: &[(PathBuf, u64)]) -> Vec<Vec<(u64, u64)>> {
    paths
        .iter()
        .map(|(p, _)| {
            let Ok(text) = fs::read_to_string(p) else {
                return Vec::new();
            };
            text.lines()
                .filter_map(|line| {
                    let mut it = line.split_whitespace();
                    let freq: u64 = it.next()?.parse().ok()?;
                    let cs: u64 = it.next()?.parse().ok()?;
                    Some((freq, cs))
                })
                .collect()
        })
        .collect()
}

/// Recovers the time-weighted active frequency ratio `f_active / f_max` from
/// `cpufreq/policy*/stats/time_in_state` deltas without idle-frequency dilution:
/// clusters sit at `f_min` while idle and only boost above `f_min` when executing,
/// so consuming `busy_core_s` top-down from highest OPP to `f_min` isolates the
/// active execution frequencies.
fn active_freq_ratio_from_tis(
    specs: &[(PathBuf, u64)],
    prev: &[Vec<(u64, u64)>],
    cur: &[Vec<(u64, u64)>],
    busy_core_s: f64,
) -> Option<f64> {
    if specs.is_empty()
        || prev.len() != specs.len()
        || cur.len() != specs.len()
        || busy_core_s <= 0.0
    {
        return None;
    }

    // Collect `(freq_ratio, delta_seconds)` across all policies in this cluster class
    let mut states: Vec<(f64, f64)> = Vec::new();
    for (idx, (_, max_khz)) in specs.iter().enumerate() {
        if *max_khz == 0 {
            continue;
        }
        let prev_map: HashMap<u64, u64> = prev[idx].iter().copied().collect();
        for &(freq_khz, cur_cs) in &cur[idx] {
            let prev_cs = prev_map.get(&freq_khz).copied().unwrap_or(cur_cs);
            let delta_s = cur_cs.saturating_sub(prev_cs) as f64 * 0.01;
            if delta_s > 0.0 {
                let ratio = (freq_khz as f64 / *max_khz as f64).clamp(0.12, 1.15);
                states.push((ratio, delta_s));
            }
        }
    }
    if states.is_empty() {
        return None;
    }

    states.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let min_ratio = states.last().map(|s| s.0).unwrap_or(0.3);

    // If multiple cores in the policy were concurrently active (`busy_core_s > total_policy_s`),
    // scale state durations proportionally; otherwise consume `busy_core_s` from highest OPP down.
    let total_tis_s: f64 = states.iter().map(|(_, dt)| *dt).sum();
    if total_tis_s <= 0.0 {
        return None;
    }
    let concurrency = (busy_core_s / total_tis_s).max(1.0);

    let mut rem_s = busy_core_s;
    let mut weighted_ratio = 0.0;
    let mut used_s = 0.0;
    for (ratio, dt) in states {
        if rem_s <= 0.0 {
            break;
        }
        let take = rem_s.min(dt * concurrency);
        weighted_ratio += ratio * take;
        used_s += take;
        rem_s -= take;
    }
    if rem_s > 0.0 {
        weighted_ratio += min_ratio * rem_s;
        used_s += rem_s;
    }

    (used_s > 0.0).then_some((weighted_ratio / used_s).clamp(0.12, 1.15))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f64, expected: f64, eps: f64) {
        let delta = (actual - expected).abs();
        assert!(
            delta <= eps,
            "expected {expected:.4}, got {actual:.4} (delta {delta:.4} > {eps})"
        );
    }

    fn base_smc_inputs(
        sys_w: f64,
        soc_w: f64,
        e_w: f64,
        p_w: f64,
        gpu_w: f64,
        agx_busy_ns: u64,
    ) -> AttributionInputs {
        AttributionInputs {
            wall_s: 3.0,
            wall_ns: 3_000_000_000,
            irq_ns: 0,
            kernel_e_busy_ns: 0,
            kernel_p_busy_ns: 0,
            agx_busy_delta_ns: Some(agx_busy_ns),
            rails: AveragedRails {
                smc_system_w: Some(sys_w),
                smc_soc_w: Some(soc_w),
                smc_e_w: Some(e_w),
                smc_p_w: Some(p_w),
                gpu_w: Some(gpu_w),
                backlight_w: Some(2.0),
                bat_discharging_w: None, // e.g. running while charging on AC!
                rapl_pkg_w: None,
                rapl_core_w: None,
                rapl_uncore_w: None,
            },
            soc_idle_floor_w: 0.60,
            gpu_idle_floor_w: 0.055,
            generic_idle_floor_w: None,
            e_freq_ratio: 0.85,
            p_freq_ratio: 0.95,
            e_core_weight: 0.14,
            p_core_weight: 1.0,
            gpu_telemetry_present: true,
        }
    }

    #[test]
    fn p_core_process_draws_far_more_watts_than_e_core_process_at_same_cpu_pct() {
        // Two single-thread processes, each at 100% of 1 core for 3.0s:
        // - `indexer` on 1 E-core (rail = 0.36W)
        // - `rustc` on 1 P-core (rail = 3.52W)
        // Total SoC PMVC = 0.60W static + (0.36+0.075 + 3.52+0.16)*1.40 = 6.36W, System = 10.5W
        let procs = vec![
            WindowProcAccum {
                pid: 100,
                ppid: 1,
                name: "indexer".to_string(),
                e_ns: 3_000_000_000,
                p_ns: 0,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 200,
                ppid: 1,
                name: "rustc".to_string(),
                e_ns: 0,
                p_ns: 3_000_000_000,
                ..Default::default()
            },
        ];
        let mut inp = base_smc_inputs(10.5, 6.361, 0.36, 3.52, 0.055, 0);
        inp.kernel_e_busy_ns = 3_000_000_000;
        inp.kernel_p_busy_ns = 3_000_000_000;

        let out = compute_attribution(&procs, &HashMap::new(), inp);
        let pid_rows = build_visible_rows(
            &out.pid_entries,
            out.breakdown.total_power_w,
            10,
            GroupMode::Process,
        );

        assert_eq!(pid_rows[0].name, "rustc");
        assert_eq!(pid_rows[1].name, "indexer");
        assert_close(pid_rows[0].cpu_pct, 100.0, 1e-4);
        assert_close(pid_rows[1].cpu_pct, 100.0, 1e-4);

        let rustc_w = pid_rows[0].est_power_w.unwrap();
        let indexer_w = pid_rows[1].est_power_w.unwrap();
        assert!(rustc_w > 4.8 && rustc_w < 5.5, "rustc_w={rustc_w}");
        assert!(indexer_w > 0.5 && indexer_w < 0.7, "indexer_w={indexer_w}");
        assert!(rustc_w > indexer_w * 8.0);

        // Exact sum conservation with System / display & hardware row
        let sum_rows: f64 = pid_rows.iter().filter_map(|r| r.est_power_w).sum();
        assert_close(sum_rows, 10.5, 1e-6);
    }

    #[test]
    fn smc_deadzone_at_low_desktop_load_uses_dvfs_and_soc_power_instead_of_zero() {
        // Reproduces real M1 desktop battery screenshot:
        // Battery = 3.64W, SoC PMVC = 1.01W, while `PP0b = 0.00W` and `PPbb = 0.00W`
        // inside the SMC shunt ADC dead-zone, with 80% active CPU across desktop apps.
        let procs = vec![
            WindowProcAccum {
                pid: 1389,
                ppid: 1,
                name: "wireplumber".to_string(),
                e_ns: 900_000_000,
                p_ns: 375_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 14653,
                ppid: 1,
                name: "omasnap".to_string(),
                p_ns: 315_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 2000,
                ppid: 1,
                name: "brave".to_string(),
                e_ns: 234_000_000,
                ..Default::default()
            },
        ];
        let mut inp = base_smc_inputs(3.64, 1.01, 0.0, 0.0, 0.055, 0);
        inp.rails.bat_discharging_w = Some(3.64);
        inp.e_freq_ratio = 0.45;
        inp.p_freq_ratio = 0.35;
        inp.kernel_e_busy_ns = 1_134_000_000;
        inp.kernel_p_busy_ns = 690_000_000;

        let out = compute_attribution(&procs, &HashMap::new(), inp);
        let rows = build_visible_rows(
            &out.app_entries,
            out.breakdown.total_power_w,
            9,
            GroupMode::App,
        );

        // Total matches live Battery discharge 3.64W, CPU is ~0.35-0.45W (NOT 0.00W!),
        // every active desktop app gets real non-zero Watts, and System row fits in 9 rows!
        assert_close(out.breakdown.total_power_w.unwrap(), 3.64, 1e-6);
        assert!(out.breakdown.cpu_power_w.unwrap() > 0.25);
        let wp = rows.iter().find(|r| r.name == "wireplumber").unwrap();
        let om = rows.iter().find(|r| r.name == "omasnap").unwrap();
        let br = rows.iter().find(|r| r.name == "brave").unwrap();
        assert!(wp.est_power_w.unwrap() > 0.12);
        assert!(om.est_power_w.unwrap() > 0.08);
        assert!(br.est_power_w.unwrap() >= 0.01);
        assert_eq!(rows.last().unwrap().kind, RowKind::SystemBaseline);
        assert!(rows.len() <= 9);
    }

    #[test]
    fn works_while_charging_via_smc_system_power() {
        let procs = vec![WindowProcAccum {
            pid: 42,
            ppid: 1,
            name: "firefox".to_string(),
            p_ns: 1_500_000_000,
            ..Default::default()
        }];
        let mut inp = base_smc_inputs(7.2, 3.6, 0.0, 1.8, 0.055, 0);
        inp.kernel_p_busy_ns = 1_500_000_000;

        let out = compute_attribution(&procs, &HashMap::new(), inp);
        assert_eq!(out.breakdown.source, PowerSourceKind::SmcSystem);
        assert!(out.app_entries[0].est_power_w.unwrap() > 2.0);
    }

    #[test]
    fn pro_max_m3_models_without_cluster_rails_use_heatpipe_soc_power_and_dvfs_split() {
        // M1 MBP 13" (`j293`), M1 Max (`j314c`), M2 Pro (`j414s`), M3 (`j504`) expose
        // `Total System Power` (`PSTR`) + `Heatpipe Power` (`PHPC`, mapped to `smc_soc_w`),
        // without `PP0b`/`PPbb` (`smc_e_w = None`, `smc_p_w = None`).
        let procs = vec![
            WindowProcAccum {
                pid: 500,
                ppid: 1,
                name: "rustc".to_string(),
                p_ns: 9_000_000_000, // 3 P-cores @ 100% over 3.0s
                ..Default::default()
            },
            WindowProcAccum {
                pid: 501,
                ppid: 1,
                name: "indexer".to_string(),
                e_ns: 3_000_000_000, // 1 E-core @ 100% over 3.0s
                ..Default::default()
            },
        ];
        let mut inp = base_smc_inputs(21.0, 15.2, 0.0, 0.0, 0.055, 0);
        inp.rails.smc_e_w = None;
        inp.rails.smc_p_w = None;
        inp.kernel_e_busy_ns = 3_000_000_000;
        inp.kernel_p_busy_ns = 9_000_000_000;

        let out = compute_attribution(&procs, &HashMap::new(), inp);
        assert_eq!(out.breakdown.source, PowerSourceKind::SmcSystem);
        assert_eq!(out.app_entries[0].name, "rustc");
        assert_eq!(out.app_entries[1].name, "indexer");
        let rustc_w = out.app_entries[0].est_power_w.unwrap();
        let indexer_w = out.app_entries[1].est_power_w.unwrap();
        assert!(
            rustc_w > 12.0,
            "expected ~13-14W on 3 P-cores, got {rustc_w}"
        );
        assert!(indexer_w > 0.3 && indexer_w < 1.0, "got {indexer_w}");
    }

    #[test]
    fn physical_core_ceiling_prevents_smc_lag_blaming_idle_daemon() {
        // Heavy workload just stopped; SMC P-cluster rail still lags at 3.5W for 1 tick,
        // while `waybar` ran for only 1.5ms (0.05% CPU) on a P-core in a 3.0s window.
        let procs = vec![WindowProcAccum {
            pid: 55,
            ppid: 1,
            name: "waybar".to_string(),
            p_ns: 1_500_000, // 0.05% of 1 core
            ..Default::default()
        }];
        let mut inp = base_smc_inputs(8.0, 5.5, 0.0, 3.5, 0.055, 0);
        inp.kernel_p_busy_ns = 1_500_000;

        let out = compute_attribution(&procs, &HashMap::new(), inp);
        let waybar_w = out.pid_entries[0].est_power_w.unwrap();
        // Must be capped to ~0.0005 * 6.8W = 0.0034W, NOT 3.5W!
        assert!(waybar_w < 0.01, "waybar falsely blamed for {waybar_w}W");
    }

    #[test]
    fn attributes_gpu_power_from_drm_fdinfo_and_agx_stats() {
        // Browser uses 5% CPU on E-core + 80% of active GPU engine time while AGX draws 4.055W
        let procs = vec![
            WindowProcAccum {
                pid: 300,
                ppid: 1,
                name: "firefox".to_string(),
                e_ns: 150_000_000,
                gpu_ns: 2_000_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 301,
                ppid: 1,
                name: "Hyprland".to_string(),
                e_ns: 90_000_000,
                gpu_ns: 500_000_000,
                ..Default::default()
            },
        ];
        // AGX busy 2.4s out of 3.0s (80% GPU busy), AGX power = 4.055W (4.0W dynamic)
        let mut inp = base_smc_inputs(11.0, 6.9, 0.10, 0.0, 4.055, 2_400_000_000);
        inp.kernel_e_busy_ns = 240_000_000;

        let out = compute_attribution(&procs, &HashMap::new(), inp);
        assert_eq!(out.app_entries[0].name, "firefox");
        assert!(out.app_entries[0].gpu_pct > 60.0);
        assert!(out.app_entries[0].est_power_w.unwrap() > 4.0);
    }

    #[test]
    fn groups_multiprocess_browser_keeps_hyprland_out_of_start_hyprland_and_filters_kthreads() {
        // Process tree:
        // systemd (1) -> start-hyprland (9) -> Hyprland (10) -> ghostty (20) -> zsh (30) -> cargo (40) -> rustc (41, 42)
        // systemd (1) -> firefox (50) -> Isolated Web Co (51), RDD Process (52)
        // kthreadd (2) -> irq/111-spi-hid-apple-irq (204, kernel thread!)
        let key = |pid| ProcKey { pid, starttime: 1 };
        let mut live_tree = HashMap::new();
        live_tree.insert(1, (0, "systemd".to_string(), key(1)));
        live_tree.insert(9, (1, "start-hyprland".to_string(), key(9)));
        live_tree.insert(10, (9, "Hyprland".to_string(), key(10)));
        live_tree.insert(20, (10, "ghostty".to_string(), key(20)));
        live_tree.insert(30, (20, "zsh".to_string(), key(30)));
        live_tree.insert(40, (30, "cargo".to_string(), key(40)));
        live_tree.insert(41, (40, "rustc".to_string(), key(41)));
        live_tree.insert(42, (40, "rustc".to_string(), key(42)));
        live_tree.insert(50, (1, "firefox".to_string(), key(50)));
        live_tree.insert(51, (50, "Isolated Web Co".to_string(), key(51)));
        live_tree.insert(52, (50, "RDD Process".to_string(), key(52)));

        let procs = vec![
            WindowProcAccum {
                pid: 10,
                ppid: 9,
                name: "Hyprland".to_string(),
                e_ns: 150_000_000,
                gpu_ns: 100_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 204,
                ppid: 2,
                name: "irq/111-spi-hid-apple-irq".to_string(),
                is_kernel_thread: true,
                e_ns: 80_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 20,
                ppid: 10,
                name: "ghostty".to_string(),
                e_ns: 100_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 40,
                ppid: 30,
                name: "cargo".to_string(),
                e_ns: 100_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 41,
                ppid: 40,
                name: "rustc".to_string(),
                p_ns: 2_500_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 42,
                ppid: 40,
                name: "rustc".to_string(),
                p_ns: 2_500_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 50,
                ppid: 1,
                name: "firefox".to_string(),
                e_ns: 200_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 51,
                ppid: 50,
                name: "Isolated Web Co".to_string(),
                p_ns: 1_000_000_000,
                ..Default::default()
            },
            WindowProcAccum {
                pid: 52,
                ppid: 50,
                name: "RDD Process".to_string(),
                gpu_ns: 500_000_000,
                ..Default::default()
            },
        ];

        let mut inp = base_smc_inputs(14.0, 9.8, 0.2, 6.0, 0.855, 600_000_000);
        inp.kernel_e_busy_ns = 630_000_000;
        inp.kernel_p_busy_ns = 6_000_000_000;

        let out = compute_attribution(&procs, &live_tree, inp);
        let names: Vec<&str> = out.app_entries.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names[0], "cargo");
        assert_eq!(out.app_entries[0].proc_count, 3);
        assert_eq!(names[1], "firefox");
        assert_eq!(out.app_entries[1].proc_count, 3);
        assert!(names.contains(&"Hyprland"), "Hyprland missing: {names:?}");
        assert!(!names.contains(&"start-hyprland"));
        assert!(!names.contains(&"irq/111-spi-hid-apple-irq"));
        // Kernel thread IS still available in raw PID mode
        assert!(out
            .pid_entries
            .iter()
            .any(|r| r.name == "irq/111-spi-hid-apple-irq"));
    }

    #[test]
    fn irq_accounting_excludes_unattributed_user_time() {
        let ticks = parse_cpu_ticks("cpu  987654 0 0 0 0 100 50 0\ncpu0 1 2 3 4 5 6 7 8\n");
        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].irq, 13);
        let mut inp = base_smc_inputs(4., 2., 0.2, 0.3, 0., 0);
        inp.kernel_e_busy_ns = 4_200_000_000;
        inp.irq_ns = 30_000_000;
        let out = compute_attribution(&[], &HashMap::new(), inp);
        let row = out
            .app_entries
            .iter()
            .find(|r| r.kind == RowKind::KernelRollup)
            .unwrap();
        assert!((row.cpu_pct - 1.).abs() < 1e-6);
        assert!(row.est_power_w.unwrap() < 0.01);
    }

    #[test]
    fn rebalances_intra_slice_thread_migration_against_kernel_cluster_totals() {
        let k = ProcKey {
            pid: 99,
            starttime: 1,
        };
        let rebalanced = rebalance_cluster_migrations(
            vec![(k, 1, "worker".to_string(), false, 0, 500_000_000)],
            250_000_000,
            250_000_000,
            true,
        );
        assert_eq!(rebalanced[0].4, 250_000_000);
        assert_eq!(rebalanced[0].5, 250_000_000);
    }

    #[test]
    fn parses_aurora_drm_fdinfo_and_agx_stats() {
        let fdinfo = "\
pos:\t0
flags:\t02400002
drm-driver:\taurora
drm-client-id:\t49
drm-engine-vertex:\t12000000 ns
drm-engine-fragment:\t38000000 ns
drm-engine-compute:\t5000000 ns
";
        let (key, ns) = parse_drm_fdinfo(fdinfo).unwrap();
        assert_eq!(key.driver, "aurora");
        assert_eq!(key.client_id, 49);
        assert_eq!(ns, 55_000_000);

        let agx = "busy_ns 3129666820\njobs 109\npstate 2\npower_mw 1520\n";
        let (pw, bns) = parse_agx_stats(agx);
        assert_close(pw.unwrap(), 1.52, 1e-6);
        assert_eq!(bns, Some(3_129_666_820));
    }

    #[test]
    #[ignore]
    fn live_hardware_e_core_vs_p_core_attribution() {
        use std::process::Command;
        use std::thread;
        use std::time::Duration;

        let mut tracker = ProcessPowerTracker::new();
        // Warm idle floor for 600ms
        for _ in 0..2 {
            thread::sleep(Duration::from_millis(300));
            tracker.subsample_rails(None);
            tracker.subsample_cpu();
        }
        tracker.finish_interval(None);

        // Spawn 1 E-core worker (cpu 0) and 1 P-core worker (cpu 4) concurrently
        let mut e_child = Command::new("taskset")
            .args(["-c", "0", "python3", "-c", "x=0\nwhile True: x+=1"])
            .spawn()
            .expect("spawn e-core worker");
        let mut p_child = Command::new("taskset")
            .args(["-c", "4", "python3", "-c", "x=0\nwhile True: x+=1"])
            .spawn()
            .expect("spawn p-core worker");

        let e_pid = e_child.id();
        let p_pid = p_child.id();

        // Let SMC 1 Hz power rails reach steady state (~1.5s), then measure a clean 3.0s window
        for step in 0..6 {
            thread::sleep(Duration::from_millis(250));
            tracker.subsample_rails(None);
            if step % 2 == 1 {
                tracker.subsample_cpu();
            }
        }
        tracker.finish_interval(None);

        for step in 0..12 {
            thread::sleep(Duration::from_millis(250));
            tracker.subsample_rails(None);
            if step % 2 == 1 {
                tracker.subsample_cpu();
            }
        }
        tracker.finish_interval(None);

        let _ = e_child.kill();
        let _ = p_child.kill();
        let _ = e_child.wait();
        let _ = p_child.wait();

        let pid_rows = tracker.rows_for(GroupMode::Process, 10);
        eprintln!("Breakdown: {:?}", tracker.last_breakdown);
        eprintln!("PID rows:");
        for r in &pid_rows {
            eprintln!(
                "  PID {:>6} | {:<27} | CPU {:>5.1}% | GPU {:>4.1}% | {:?} W",
                r.pid, r.name, r.cpu_pct, r.gpu_pct, r.est_power_w
            );
        }

        let p_row = pid_rows
            .iter()
            .find(|r| r.pid == p_pid)
            .expect("P-core worker row");
        let e_row = pid_rows
            .iter()
            .find(|r| r.pid == e_pid)
            .expect("E-core worker row");

        assert!(p_row.cpu_pct > 85.0);
        assert!(e_row.cpu_pct > 85.0);
        if tracker.topology.has_efficiency_cores && tracker.last_breakdown.total_power_w.is_some() {
            let pw = p_row.est_power_w.unwrap();
            let ew = e_row.est_power_w.unwrap();
            assert!(
                pw > ew * 4.0,
                "Expected P-core worker ({pw:.2}W) >> E-core worker ({ew:.2}W)"
            );
        }
    }
}
