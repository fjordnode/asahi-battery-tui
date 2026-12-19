# asahi-battery-tui

A lightweight Rust terminal UI for monitoring battery health, power draw, temperatures, sleep drain, and **hardware-calibrated per-app & per-process Watt draw** on **Asahi Linux (Apple Silicon Macs)** — with automatic fallbacks for generic x86/ARM Linux laptops.

## Features

- **Battery & Charger Telemetry** — Live charge percentage, discharge/charge rate (W), voltage, current, temperature, wear %, cycle count, time remaining, and USB-C PD port status from `/sys/class/power_supply`.
- **Hardware-Calibrated Per-App & Per-Process Watt Draw** —
  - Directly integrates Asahi `macsmc_hwmon` hardware rails (`Total System Power`, `SoC PMVC` / `Heatpipe Power`, and `E-cluster`/`P-cluster` shunts) fused with `cpufreq/policy*/stats/time_in_state` DVFS active frequencies, so **live Watt draw works both on battery and while charging/on AC** across M1, M1 Pro/Max, M2, M2 Pro/Max, and M3 models.
  - Tracks per-process GPU engine nanoseconds from DRM `/proc/<pid>/fdinfo/*` paired with Apple AGX `agx_stats` (`power_mw`, `busy_ns`), plus block storage I/O from `/proc/<pid>/io`.
  - Uses nanosecond scheduler accounting (`/proc/<pid>/schedstat` + per-thread E/P cluster attribution) with silent sub-interval integration and automatic E/P migration rebalancing.
  - Groups multi-process apps (browsers, Electron apps, `cargo`/`rustc`) cleanly into **Apps** view by default, with an instant toggle (`g`) to raw **PIDs** view, plus a `Kernel & interrupts` row for observed kernel threads and IRQ/softIRQ time. Apps include their own system calls. Unassigned power stays in the `System / display & hardware` baseline.
  - Automatically falls back to Intel/AMD RAPL (`energy_uj`), GPU `hwmon` (`amdgpu`/`i915`/`xe`), and backlight + `cpufreq`-weighted dynamic attribution on non-Asahi Linux laptops.
- **High-Resolution Braille Graphs** — Live sparklines for Charge %, Battery Power (W) with AC connect/disconnect markers, and Temperature (°C), plus optional 24-hour persistent CSV history (`--history` with `1h` / `6h` / `12h` / `24h` views).
- **Automatic Sleep Drain Log** — Detects deep sleep and s2idle using `CLOCK_BOOTTIME` and `CLOCK_MONOTONIC`. Before and After show the battery gauge readings. When available, Net Δ and Δ%/hr use the signed change in `charge_counter` relative to the starting `charge_full`. Average watts use the same charge change and the mean of the two voltage samples. Gauge readings can shift on wake, so their difference may disagree with Net Δ. Negative values mean discharge.
  - The log falls back to changes in reported percentage and remaining energy when counter data is missing, unchanged or implausible. A counter reset can still resemble a valid change. The log at `~/.local/share/asahi-battery-tui/sleep_log.csv` preserves its original six columns. Entries measured with the charge counter append `counter`, signed percentage points and signed Wh.
- **17 Built-in Themes** — Catppuccin, Nord, Gruvbox, Tokyo Night, Rose Pine, Kanagawa, Everforest, Flexoki Light, Matugen dynamic colors, and more (`t` for live theme picker).

## Installation

### From source (Cargo)

```bash
git clone https://github.com/fjordnode/asahi-battery-tui.git
cd asahi-battery-tui
cargo install --path .
```

Or build without installing:

```bash
cargo build --release
./target/release/asahi-battery-tui
```

## Usage

```bash
asahi-battery-tui [OPTIONS]
```

### Options

| Flag | Description |
| --- | --- |
| `--interval <secs>` | Refresh interval in seconds (default: `3`) |
| `--theme <name>` | Color theme (default: `catppuccin`) |
| `--history` | Enable 24h persistent CSV history (`~/.local/share/asahi-battery-tui/history.csv`) |
| `--pids` | Start in per-PID process view instead of grouped apps |
| `-h`, `--help` | Show help and available themes |

### Keybindings

| Key | Action |
| --- | --- |
| `q` / `Esc` | Quit |
| `+` / `-` | Adjust refresh speed (`0.5s` – `10.0s`) |
| `g` | Toggle **Apps** grouping vs. individual **PIDs** |
| `t` | Open live theme picker (`j`/`k` or arrows, `Enter` to confirm) |
| `s` | Open sleep drain log (`j`/`k` to scroll) |
| `h` | Cycle history timeframe (`Live` → `1h` → `6h` → `12h` → `24h`, with `--history`) |
| `r` | Refresh frozen history snapshot |

## License

[MIT](LICENSE)
