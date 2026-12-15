# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Run

```bash
cargo build --release        # optimized build (LTO enabled)
cargo run --release           # run the TUI
cargo run --release -- --help # show CLI options
cargo test                    # run all tests
cargo test -- sleep::tests::sleep_event_csv_roundtrip  # run a single test
```

The binary requires Linux sysfs (`/sys/class/power_supply`, `/sys/class/hwmon`, `/proc`). It works on any Linux laptop but was designed for Asahi Linux on Apple Silicon Macs.

## CLI Flags

`--interval <secs>` (default 3), `--theme <name>` (default catppuccin), `--history` (enable 24h CSV persistence), `--pids` (start in per-PID process view instead of grouped apps).

## Architecture

Single-binary Rust TUI using **ratatui** + **crossterm**. No async runtime; the main loop polls `crossterm::event` with sub-interval wakeups for hardware power rail integration (250ms) and active CPU sampling (500ms), redrawing the terminal only on UI refresh ticks or input events.

### Modules

- **`main.rs`** — App state struct, CLI parsing, main event loop, sleep/history orchestration.
- **`hardware.rs`** — Sysfs discovery and readers for `/sys/class/power_supply` (battery, AC, USB-C PD ports) and `/sys/class/hwmon` temperature sensors.
- **`power.rs`** — Hardware-calibrated per-app and per-process Watt attribution engine (`ProcessPowerTracker`). Integrates Asahi `macsmc_hwmon` rails (`Total System Power`, `SoC PMVC`, `E-cluster`, `P-cluster`) + Apple AGX `agx_stats` (`power_mw`, `busy_ns`) + DRM `/proc/<pid>/fdinfo/*` GPU engine nanoseconds + `/proc/<pid>/schedstat` & per-thread E/P cluster time + `/proc/<pid>/io` block storage bytes, with RAPL and backlight/cpufreq fallbacks on generic Linux. Supports instant toggling (`g`) between process-tree `Apps` grouping and raw `PIDs`.
- **`ui.rs`** — All rendering via `draw(frame, &app)`. Custom braille-dot line graph renderer (`render_braille_line`). Layout: left column (battery info, charger, temps) + right column (3 sparkline graphs) + bottom app/process power table + footer. Theme picker and sleep log are modal overlays.
- **`theme.rs`** — `Theme` struct with 11 color fields and `THEME_NAMES` constant. Add new themes by adding to `THEME_NAMES` and a match arm in `Theme::from_name`. Colors are sourced from Omarchy `colors.toml` convention.
- **`sleep.rs`** — Sleep/wake detection via wall-clock gap (threshold: 30s). `SleepEvent` with CSV serialization. Persistent log at `~/.local/share/asahi-battery-tui/sleep_log.csv`, auto-pruned to 30 days.
- **`history.rs`** — Optional 24h CSV history at `~/.local/share/asahi-battery-tui/history.csv`. `HistorySample` with CSV round-trip. `query_timeframe()` buckets samples into fixed-size arrays for graph rendering, interpolating charge during sleep gaps.

### Data Flow

1. `discover_power_sources()` scans sysfs once at startup to find battery/AC/USB-C port paths
2. Each tick: `read_battery()` → `read_charger()` → `read_temps()` → push to ring buffers (`VecDeque`, max 1200 points)
3. Every 3rd tick: `read_top_processes()` diffs `/proc/stat` CPU times
4. Sleep detection compares wall-clock deltas between ticks; gaps > 30s trigger a `SleepEvent`
5. `ui::draw()` reads `&App` immutably to render the full frame

### `asahi-only-app/`

Contains an earlier copy of the source that was Asahi-specific. The root `src/` is the current, generic-Linux version.

## Persistent Data

Both files live in `~/.local/share/asahi-battery-tui/`:
- `history.csv` — `timestamp,capacity,power_w,temp_c,voltage_v` (pruned to 24h)
- `sleep_log.csv` — `wake_time,duration_s,cap_before,cap_after,energy_before_wh,energy_after_wh` (pruned to 30 days)
