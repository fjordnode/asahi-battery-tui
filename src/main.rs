extern crate libc;

mod hardware;
mod history;
mod logs;
mod power;
mod sleep;
mod theme;
mod ui;

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::ExecutableCommand;
use ratatui::prelude::*;

use hardware::*;
use history::{append_sample, load_history, prune_history, HistorySample, Timeframe};
use power::{GroupMode, PowerBreakdown, ProcRow, ProcessPowerTracker};
use sleep::{
    append_sleep_event, load_sleep_log, prune_sleep_log, SleepEvent, SLEEP_DETECT_THRESHOLD_S,
};
use theme::{is_dynamic_theme_name, Theme, THEME_NAMES};

// ── Constants ───────────────────────────────────────────────────────────────

const HISTORY_LEN: usize = 1200;
const RAIL_SUBSAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const CPU_SUBSAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const INITIAL_WARMUP_INTERVAL: Duration = Duration::from_millis(400);

// ── Data types ──────────────────────────────────────────────────────────────

struct PendingSleepEvent {
    counter: Option<sleep::CounterDelta>,
    wake_time: u64,
    duration_s: u64,
    cap_before: f64,
    energy_before_wh: f64,
}

pub struct App {
    pub bat: Option<Battery>,
    pub charger: Option<Charger>,
    pub temps: Vec<(String, f64)>,
    pub procs: Vec<ProcRow>,
    pub power_breakdown: PowerBreakdown,
    pub group_mode: GroupMode,
    pub sensors: Vec<TempSensor>,
    pub charge_hist: VecDeque<f64>,
    pub power_hist: VecDeque<f64>,
    pub temp_hist: VecDeque<f64>,
    pub volt_hist: VecDeque<f64>,
    pub ac_hist: VecDeque<Option<bool>>,
    pub interval: Duration,
    pub tick: u64,
    // theme
    pub theme_idx: usize,
    pub theme: Theme,
    // theme picker overlay
    pub picker_open: bool,
    pub picker_cursor: usize,
    // sleep tracking
    pub last_suspend: Option<Duration>,
    pub last_capacity: f64,
    pub last_energy_wh: f64,
    pub sleep_log: Vec<SleepEvent>,
    pub sleep_log_open: bool,
    pub sleep_log_scroll: usize,
    // history
    pub history_enabled: bool,
    pub history: Vec<HistorySample>,
    pub timeframe: Timeframe,
    pub history_anchor: Option<u64>,
    // discovered power-supply paths (Linux sysfs)
    pub battery_path: Option<PathBuf>,
    pub ac_path: Option<PathBuf>,
    pub port_paths: Vec<PathBuf>,
}

// ── CLI parsing ─────────────────────────────────────────────────────────────

fn parse_args() -> (Duration, usize, bool, GroupMode) {
    parse_args_from(std::env::args())
}

fn parse_args_from<I, S>(args: I) -> (Duration, usize, bool, GroupMode)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut interval = 3u64;
    let mut theme_idx: usize = 0;
    let mut history = false;
    let mut group_mode = GroupMode::App;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--interval" => {
                if let Some(val) = args.get(i + 1) {
                    interval = val.parse().unwrap_or(3);
                    i += 1;
                }
            }
            "--theme" => {
                if let Some(val) = args.get(i + 1) {
                    theme_idx = THEME_NAMES.iter().position(|&n| n == val).unwrap_or(0);
                    i += 1;
                }
            }
            "--history" => {
                history = true;
            }
            "--pids" | "--processes" => {
                group_mode = GroupMode::Process;
            }
            "--help" | "-h" => {
                eprintln!("Usage: asahi-battery-tui [OPTIONS]");
                eprintln!();
                eprintln!("Options:");
                eprintln!("  --interval <secs>  Refresh interval (default: 3)");
                eprintln!("  --theme <name>     Color theme (default: catppuccin)");
                eprintln!("                     Themes: {}", THEME_NAMES.join(", "));
                eprintln!("  --history          Enable persistent history (24h CSV log)");
                eprintln!(
                    "  --pids             Start in per-PID process view instead of grouped apps"
                );
                eprintln!();
                eprintln!("Keys:");
                eprintln!("  q/Esc   Quit");
                eprintln!("  +/-     Adjust refresh speed");
                eprintln!("  g       Toggle App grouping vs individual PIDs");
                eprintln!("  t       Theme picker");
                eprintln!("  s       Sleep log");
                eprintln!("  h       Cycle history timeframe (with --history)");
                eprintln!("  r       Refresh frozen history snapshot");
                std::process::exit(0);
            }
            _ => {}
        }
        i += 1;
    }
    (
        Duration::from_secs(interval.max(1)),
        theme_idx,
        history,
        group_mode,
    )
}

fn battery_discharging_power(battery: Option<&Battery>) -> Option<f64> {
    let b = battery?;
    if !b.charging && b.status == "Discharging" && b.power_w > 0.0 {
        Some(b.power_w)
    } else {
        None
    }
}

// ── Main loop ───────────────────────────────────────────────────────────────

const HISTORY_MAX_AGE_S: u64 = 24 * 3600;
const SLEEP_LOG_MAX_AGE_S: u64 = 30 * 24 * 3600;

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct TerminalGuard {
    raw_enabled: bool,
    alt_enabled: bool,
}

impl TerminalGuard {
    fn new() -> Self {
        Self {
            raw_enabled: false,
            alt_enabled: false,
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.raw_enabled {
            let _ = disable_raw_mode();
        }
        if self.alt_enabled {
            let _ = io::stdout().execute(LeaveAlternateScreen);
        }
    }
}

fn main() -> io::Result<()> {
    let (interval, theme_idx, history_enabled, group_mode) = parse_args();

    let (history_vec, timeframe) = if history_enabled {
        let mut h = load_history();
        prune_history(HISTORY_MAX_AGE_S);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let cutoff = now.saturating_sub(HISTORY_MAX_AGE_S);
        h.retain(|s| s.timestamp >= cutoff);
        (h, Timeframe::Live)
    } else {
        (Vec::new(), Timeframe::Live)
    };

    let mut terminal_guard = TerminalGuard::new();
    enable_raw_mode()?;
    terminal_guard.raw_enabled = true;
    io::stdout().execute(EnterAlternateScreen)?;
    terminal_guard.alt_enabled = true;

    run_app(
        interval,
        theme_idx,
        history_enabled,
        history_vec,
        timeframe,
        group_mode,
    )
}

fn theme_for_index(theme_idx: usize) -> Theme {
    Theme::from_name(THEME_NAMES[theme_idx])
}

fn detect_pending_sleep_event(
    previous: Option<Duration>,
    current: Option<Duration>,
    last_capacity: f64,
    last_energy_wh: f64,
    wall_now: u64,
) -> Option<PendingSleepEvent> {
    if last_capacity <= 0.0 {
        return None;
    }

    let suspended = current?.checked_sub(previous?)?.as_secs_f64().round() as u64;
    if suspended < SLEEP_DETECT_THRESHOLD_S {
        return None;
    }

    Some(PendingSleepEvent {
        counter: None,
        wake_time: wall_now,
        duration_s: suspended,
        cap_before: last_capacity,
        energy_before_wh: last_energy_wh,
    })
}

fn finalize_sleep_event(pending: PendingSleepEvent, bat: &Battery) -> SleepEvent {
    SleepEvent {
        wake_time: pending.wake_time,
        duration_s: pending.duration_s,
        cap_before: pending.cap_before,
        cap_after: bat.capacity,
        energy_before_wh: pending.energy_before_wh,
        energy_after_wh: bat.energy_now_wh,
        counter: pending.counter,
    }
}

fn run_app(
    interval: Duration,
    theme_idx: usize,
    history_enabled: bool,
    history_vec: Vec<HistorySample>,
    timeframe: Timeframe,
    group_mode: GroupMode,
) -> io::Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut last_counter = None;

    prune_sleep_log(SLEEP_LOG_MAX_AGE_S);
    let mut sleep_log = load_sleep_log();
    let boot_now = current_unix_secs();
    let sleep_cutoff = boot_now.saturating_sub(SLEEP_LOG_MAX_AGE_S);
    sleep_log.retain(|e| e.wake_time >= sleep_cutoff);

    let mut reference_uv = None;
    let power_sources = discover_power_sources();
    let sensors = discover_temp_sensors();
    let mut power_tracker = ProcessPowerTracker::new();

    let mut app = App {
        bat: None,
        charger: None,
        temps: Vec::new(),
        procs: Vec::new(),
        power_breakdown: PowerBreakdown::default(),
        group_mode,
        sensors,
        charge_hist: VecDeque::with_capacity(HISTORY_LEN),
        power_hist: VecDeque::with_capacity(HISTORY_LEN),
        temp_hist: VecDeque::with_capacity(HISTORY_LEN),
        volt_hist: VecDeque::with_capacity(HISTORY_LEN),
        ac_hist: VecDeque::with_capacity(HISTORY_LEN),
        interval,
        tick: 0,
        theme_idx,
        theme: theme_for_index(theme_idx),
        picker_open: false,
        picker_cursor: theme_idx,
        last_suspend: None,
        last_capacity: 0.0,
        last_energy_wh: 0.0,
        sleep_log,
        sleep_log_open: false,
        sleep_log_scroll: 0,
        history_enabled,
        history: history_vec,
        timeframe,
        history_anchor: if timeframe == Timeframe::Live {
            None
        } else {
            Some(boot_now)
        },
        battery_path: power_sources.battery,
        ac_path: power_sources.ac,
        port_paths: power_sources.ports,
    };

    let mut snapshot = None;
    let mut last_refresh = Instant::now() - app.interval;
    let mut last_rail_sample = Instant::now();
    let mut last_cpu_sample = Instant::now();
    let mut warmup_pending = false;
    let mut needs_draw = true;

    loop {
        let effective_interval = if warmup_pending {
            INITIAL_WARMUP_INTERVAL.min(app.interval)
        } else {
            app.interval
        };

        // Check before any new counter sample. Refresh immediately on resume,
        // even if the display interval is long (monotonic clocks pause in sleep).
        let suspended = sleep::suspended_time();
        let resumed = matches!((app.last_suspend, suspended), (Some(a),Some(b)) if b.saturating_sub(a).as_secs() >= SLEEP_DETECT_THRESHOLD_S);
        if !resumed && warmup_pending && last_refresh.elapsed() >= effective_interval {
            // Fast 400ms first process/power integral so the table populates right away
            if let Some(bat) = app
                .battery_path
                .as_deref()
                .and_then(|path| read_battery(path, &mut reference_uv))
            {
                app.last_capacity = bat.capacity;
                app.last_energy_wh = bat.energy_now_wh;
                app.bat = Some(bat);
            }
            let bat_w = battery_discharging_power(app.bat.as_ref());
            power_tracker.finish_interval(bat_w);
            app.procs = power_tracker.entries_for(app.group_mode).to_vec();
            app.power_breakdown = power_tracker.last_breakdown.clone();
            let now = Instant::now();
            last_refresh = now;
            last_rail_sample = now;
            last_cpu_sample = now;
            warmup_pending = false;
            needs_draw = true;
        } else if resumed || (!warmup_pending && last_refresh.elapsed() >= app.interval) {
            let counter = app
                .battery_path
                .as_deref()
                .and_then(hardware::read_charge_counter);
            let wall_now = current_unix_secs();
            if is_dynamic_theme_name(THEME_NAMES[app.theme_idx]) {
                app.theme = theme_for_index(app.theme_idx);
            }

            let bat = app
                .battery_path
                .as_deref()
                .and_then(|path| read_battery(path, &mut reference_uv));
            app.charger = read_charger(app.ac_path.as_deref(), &app.port_paths);
            app.temps = read_temps(&app.sensors);

            if app.charge_hist.len() >= HISTORY_LEN {
                app.charge_hist.pop_front();
            }
            if app.power_hist.len() >= HISTORY_LEN {
                app.power_hist.pop_front();
            }
            if app.temp_hist.len() >= HISTORY_LEN {
                app.temp_hist.pop_front();
            }
            if app.volt_hist.len() >= HISTORY_LEN {
                app.volt_hist.pop_front();
            }
            if app.ac_hist.len() >= HISTORY_LEN {
                app.ac_hist.pop_front();
            }

            if let Some(ref b) = bat {
                app.charge_hist.push_back(b.capacity);
                app.power_hist.push_back(b.power_w);
                app.temp_hist.push_back(b.temp_c);
                app.volt_hist.push_back(b.voltage_v);
            } else {
                app.charge_hist.push_back(f64::NAN);
                app.power_hist.push_back(f64::NAN);
                app.temp_hist.push_back(f64::NAN);
                app.volt_hist.push_back(f64::NAN);
            }
            app.ac_hist
                .push_back(app.charger.as_ref().map(|c| c.ac_online));

            app.tick += 1;
            if app.tick == 1 {
                // Prime initial rail reading and schedule 400ms warmup for first process window
                power_tracker.subsample_rails(battery_discharging_power(bat.as_ref()));
                warmup_pending = true;
            } else {
                power_tracker.finish_interval(battery_discharging_power(bat.as_ref()));
                app.procs = power_tracker.entries_for(app.group_mode).to_vec();
                app.power_breakdown = power_tracker.last_breakdown.clone();
            }

            if let Some(bat) = bat {
                // History logging
                if app.history_enabled {
                    let sample = HistorySample {
                        timestamp: wall_now,
                        capacity: bat.capacity,
                        power_w: bat.power_w,
                        temp_c: bat.temp_c,
                        voltage_v: bat.voltage_v,
                        ac_online: app.charger.as_ref().map(|c| c.ac_online),
                    };
                    append_sample(&sample);
                    app.history.push(sample);

                    // Periodic file prune (every 500 ticks)
                    if app.tick.is_multiple_of(500) {
                        prune_history(HISTORY_MAX_AGE_S);
                    }

                    // In-memory retain to 24h
                    let cutoff = wall_now.saturating_sub(HISTORY_MAX_AGE_S);
                    if let Some(first) = app.history.first() {
                        if first.timestamp < cutoff {
                            app.history.retain(|s| s.timestamp >= cutoff);
                        }
                    }
                }

                if let Some(mut pending) = detect_pending_sleep_event(
                    app.last_suspend,
                    suspended,
                    app.last_capacity,
                    app.last_energy_wh,
                    wall_now,
                ) {
                    if let (Some(pre), Some(post), Some(prev)) =
                        (last_counter, counter, app.bat.as_ref())
                    {
                        pending.counter = sleep::CounterDelta::measure(
                            pre,
                            post,
                            prev.charge_full_uah,
                            prev.voltage_v,
                            bat.voltage_v,
                            pending.duration_s,
                        );
                    }
                    let event = finalize_sleep_event(pending, &bat);
                    append_sleep_event(&event);
                    app.sleep_log.push(event);
                }
                if app.tick.is_multiple_of(500) {
                    prune_sleep_log(SLEEP_LOG_MAX_AGE_S);
                }
                let sleep_cutoff = wall_now.saturating_sub(SLEEP_LOG_MAX_AGE_S);
                if let Some(first) = app.sleep_log.first() {
                    if first.wake_time < sleep_cutoff {
                        app.sleep_log.retain(|e| e.wake_time >= sleep_cutoff);
                    }
                }
                last_counter = counter;
                app.last_suspend = suspended;
                app.last_capacity = bat.capacity;
                app.last_energy_wh = bat.energy_now_wh;
                app.bat = Some(bat);
            } else {
                app.last_suspend = None;
                last_counter = None;
                reference_uv = None;
                app.last_capacity = 0.0;
                app.last_energy_wh = 0.0;
                app.bat = None;
            }
            let now = Instant::now();
            last_refresh = now;
            last_rail_sample = now;
            last_cpu_sample = now;
            needs_draw = true;
        } else {
            // Silent background sub-sampling between UI draws
            if last_rail_sample.elapsed() >= RAIL_SUBSAMPLE_INTERVAL {
                let bat_w = app
                    .battery_path
                    .as_deref()
                    .and_then(read_battery_discharging_w);
                power_tracker.subsample_rails(bat_w);
                last_rail_sample = Instant::now();
            }
            if last_cpu_sample.elapsed() >= CPU_SUBSAMPLE_INTERVAL {
                // Bound awake time included before sleep to one CPU poll.
                last_counter = app
                    .battery_path
                    .as_deref()
                    .and_then(hardware::read_charge_counter);
                power_tracker.subsample_cpu();
                last_cpu_sample = Instant::now();
            }
        }

        if needs_draw {
            terminal.draw(|f| ui::draw(f, &app, &mut snapshot))?;
            needs_draw = false;
        }

        // Poll until next UI refresh or next background sub-sample
        let next_ui_rem = if warmup_pending {
            INITIAL_WARMUP_INTERVAL
                .min(app.interval)
                .saturating_sub(last_refresh.elapsed())
        } else {
            app.interval.saturating_sub(last_refresh.elapsed())
        };
        let next_rail_rem = RAIL_SUBSAMPLE_INTERVAL.saturating_sub(last_rail_sample.elapsed());
        let next_cpu_rem = CPU_SUBSAMPLE_INTERVAL.saturating_sub(last_cpu_sample.elapsed());
        let poll_timeout = next_ui_rem.min(next_rail_rem).min(next_cpu_rem);

        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Resize(_, _) => {
                    needs_draw = true;
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    needs_draw = true;
                    if app.picker_open {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('t') | KeyCode::Char('q') => {
                                app.theme = theme_for_index(app.theme_idx);
                                app.picker_open = false;
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                if app.picker_cursor > 0 {
                                    app.picker_cursor -= 1;
                                }
                                app.theme = theme_for_index(app.picker_cursor);
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                if app.picker_cursor + 1 < THEME_NAMES.len() {
                                    app.picker_cursor += 1;
                                }
                                app.theme = theme_for_index(app.picker_cursor);
                            }
                            KeyCode::Enter => {
                                app.theme_idx = app.picker_cursor;
                                app.theme = theme_for_index(app.theme_idx);
                                app.picker_open = false;
                            }
                            _ => {}
                        }
                    } else if app.sleep_log_open {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('s') | KeyCode::Char('q') => {
                                app.sleep_log_open = false;
                            }
                            KeyCode::Up | KeyCode::Char('k') => {
                                app.sleep_log_scroll = app.sleep_log_scroll.saturating_sub(1);
                            }
                            KeyCode::Down | KeyCode::Char('j') => {
                                app.sleep_log_scroll = app.sleep_log_scroll.saturating_add(1);
                            }
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') | KeyCode::Esc => break,
                            KeyCode::Char('+') | KeyCode::Char('=') => {
                                let ms = app.interval.as_millis().max(1000) - 500;
                                app.interval = Duration::from_millis(ms.max(500) as u64);
                            }
                            KeyCode::Char('-') => {
                                let ms = app.interval.as_millis() + 500;
                                app.interval = Duration::from_millis(ms.min(10_000) as u64);
                            }
                            KeyCode::Char('g') => {
                                app.group_mode = app.group_mode.toggle();
                                app.procs = power_tracker.entries_for(app.group_mode).to_vec();
                            }
                            KeyCode::Char('t') => {
                                app.picker_cursor = app.theme_idx;
                                app.picker_open = true;
                            }
                            KeyCode::Char('s') => {
                                app.sleep_log_scroll = 0;
                                app.sleep_log_open = true;
                            }
                            KeyCode::Char('h') => {
                                if app.history_enabled {
                                    snapshot = None;
                                    let next = app.timeframe.next();
                                    if next == Timeframe::Live {
                                        app.history_anchor = None;
                                    } else if app.timeframe == Timeframe::Live
                                        || app.history_anchor.is_none()
                                    {
                                        app.history_anchor = Some(current_unix_secs());
                                    }
                                    app.timeframe = next;
                                }
                            }
                            KeyCode::Char('r')
                                if app.history_enabled && app.timeframe != Timeframe::Live =>
                            {
                                snapshot = None;
                                app.history_anchor = Some(current_unix_secs());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f64, expected: f64) {
        let delta = (actual - expected).abs();
        assert!(
            delta < 1e-6,
            "expected {expected}, got {actual} (delta {delta})"
        );
    }

    fn demo_battery(capacity: f64, energy_now_wh: f64) -> Battery {
        Battery {
            charge_full_uah: 3700000,
            capacity,
            status: "Discharging".to_string(),
            power_w: 3.5,
            charging: false,
            voltage_v: 11.1,
            current_a: 0.3,
            temp_c: 25.0,
            health: "Good".to_string(),
            cycle_count: 10,
            energy_now_wh,
            energy_full_wh: 40.0,
            energy_design_wh: 45.0,
            time_to_empty_s: 3600,
            time_to_full_s: 0,
            model: "Demo".to_string(),
            mfg_date: "2024-01-01".to_string(),
        }
    }

    #[test]
    fn parse_args_defaults() {
        let (interval, theme_idx, history, group_mode) = parse_args_from(["asahi-battery-tui"]);
        assert_eq!(interval, Duration::from_secs(3));
        assert_eq!(theme_idx, 0);
        assert!(!history);
        assert_eq!(group_mode, GroupMode::App);
    }

    #[test]
    fn parse_args_interval_is_clamped() {
        let (interval, _, _, _) = parse_args_from(["asahi-battery-tui", "--interval", "0"]);
        assert_eq!(interval, Duration::from_secs(1));
    }

    #[test]
    fn parse_args_invalid_interval_falls_back() {
        let (interval, _, _, _) = parse_args_from(["asahi-battery-tui", "--interval", "abc"]);
        assert_eq!(interval, Duration::from_secs(3));
    }

    #[test]
    fn parse_args_parses_theme_history_and_pids_flags() {
        let (interval, theme_idx, history, group_mode) = parse_args_from([
            "asahi-battery-tui",
            "--interval",
            "5",
            "--theme",
            "nord",
            "--history",
            "--pids",
        ]);
        assert_eq!(interval, Duration::from_secs(5));
        assert_eq!(
            theme_idx,
            THEME_NAMES.iter().position(|&n| n == "nord").unwrap()
        );
        assert!(history);
        assert_eq!(group_mode, GroupMode::Process);
    }

    #[test]
    fn parse_args_unknown_theme_falls_back_to_default() {
        let (_, theme_idx, _, _) = parse_args_from(["asahi-battery-tui", "--theme", "not-a-theme"]);
        assert_eq!(theme_idx, 0);
    }

    #[test]
    fn detects_pending_sleep_event_after_resume_gap() {
        let pending = detect_pending_sleep_event(
            Some(Duration::ZERO),
            Some(Duration::from_secs(90)),
            45.12,
            17.727,
            1_090,
        )
        .unwrap();
        assert_eq!(pending.wake_time, 1_090);
        assert_eq!(pending.duration_s, 90);
        assert_close(pending.cap_before, 45.12);
        assert_close(pending.energy_before_wh, 17.727);
    }

    #[test]
    fn long_awake_intervals_do_not_trigger_sleep() {
        let unchanged = Some(Duration::from_secs(100));
        assert!(detect_pending_sleep_event(unchanged, unchanged, 50.0, 20.0, 99999).is_none());
    }

    #[test]
    fn ignores_short_resume_gaps() {
        assert!(detect_pending_sleep_event(
            Some(Duration::ZERO),
            Some(Duration::from_secs(20)),
            45.12,
            17.727,
            1_020
        )
        .is_none());
    }

    #[test]
    fn finalizes_sleep_event_using_confirmed_post_resume_sample() {
        let pending = PendingSleepEvent {
            counter: None,
            wake_time: 1_090,
            duration_s: 90,
            cap_before: 45.12,
            energy_before_wh: 17.727,
        };

        let resumed_battery = demo_battery(13.70, 5.386);
        let event = finalize_sleep_event(pending, &resumed_battery);

        assert_close(event.cap_before, 45.12);
        assert_close(event.cap_after, 13.70);
        assert_close(event.energy_before_wh, 17.727);
        assert_close(event.energy_after_wh, 5.386);
    }

    #[test]
    fn battery_discharging_power_ignores_charging_and_inhibited_ac() {
        let mut bat = demo_battery(80.0, 32.0);
        assert_eq!(battery_discharging_power(Some(&bat)), Some(3.5));

        bat.status = "Charging".to_string();
        bat.charging = true;
        bat.power_w = 22.0;
        assert_eq!(battery_discharging_power(Some(&bat)), None);

        bat.status = "Not charging".to_string();
        bat.charging = false;
        bat.power_w = 0.0;
        assert_eq!(battery_discharging_power(Some(&bat)), None);
    }
}
