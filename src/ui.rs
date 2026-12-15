use std::borrow::Cow;

use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

use crate::history::{query_timeframe_at, Timeframe};
use crate::power::{build_visible_rows, GroupMode, PowerSourceKind, RowKind};
use crate::theme::{Theme, THEME_NAMES};
use crate::App;

// ── braille line graph ──────────────────────────────────────────────────────

const BRAILLE_BASE: u32 = 0x2800;
const BRAILLE_DOTS: [(usize, usize, u32); 8] = [
    (0, 0, 0x01),
    (0, 1, 0x02),
    (0, 2, 0x04),
    (0, 3, 0x40),
    (1, 0, 0x08),
    (1, 1, 0x10),
    (1, 2, 0x20),
    (1, 3, 0x80),
];
const SLEEP_LOG_MIN_DURATION_S: u64 = 30 * 60;

struct GraphSpec<'a> {
    title: &'a str,
    unit: &'a str,
    color: Color,
    floor: Option<f64>,
    ceil: Option<f64>,
    timestamps: Option<&'a [u64]>,
    show_minmax: bool,
    live_value: Option<f64>,
    markers: Option<&'a [(u64, bool)]>,
    live_markers: Option<&'a [(usize, bool)]>,
    state_strip: Option<&'a [Option<bool>]>,
    h_guides: GuideLines,
    x_label_step_s: u64,
}

#[derive(Clone, Copy)]
enum GuideLines {
    None,
    Fixed(f64),
    Auto(usize),
}

#[derive(Clone, Copy)]
struct GuideRow {
    value: f64,
    braille_mask: u32,
}

fn transition_markers_from_states(states: &[Option<bool>]) -> Vec<(usize, bool)> {
    let mut markers = Vec::new();
    let mut prev: Option<bool> = None;
    for (idx, state) in states.iter().enumerate() {
        if let Some(cur) = state {
            if let Some(p) = prev {
                if *cur != p {
                    markers.push((idx, *cur));
                }
            }
            prev = Some(*cur);
        }
    }
    markers
}

fn graph_row_spans(
    row: &str,
    guide_style: Option<Style>,
    _guide_mask: Option<u32>,
    data_color: Color,
    col_colors: Option<&[Color]>,
) -> Vec<Span<'static>> {
    let data_style = Style::default().fg(data_color);

    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut current_style: Option<Style> = None;

    for (col, ch) in row.chars().enumerate() {
        let code = braille_code(ch);
        let show_guide = guide_style.is_some() && code == Some(0);
        let is_blank = code == Some(0) || ch == ' ';
        let out_ch = if show_guide { '─' } else { ch };

        let style = if show_guide || is_blank {
            guide_style.unwrap_or(data_style)
        } else {
            col_colors
                .and_then(|cc| cc.get(col))
                .map(|&c| Style::default().fg(c))
                .unwrap_or(data_style)
        };

        if let Some(prev_style) = current_style.filter(|&s| s != style) {
            spans.push(Span::styled(std::mem::take(&mut buf), prev_style));
        }
        current_style = Some(style);
        buf.push(out_ch);
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, current_style.unwrap_or(data_style)));
    }

    spans
}

fn braille_code(ch: char) -> Option<u32> {
    match ch {
        '\u{2800}' | ' ' => Some(0),
        c if (BRAILLE_BASE..BRAILLE_BASE + 0x100).contains(&(c as u32)) => {
            Some(c as u32 - BRAILLE_BASE)
        }
        _ => None,
    }
}

fn braille_row_mask(dot_row: usize) -> u32 {
    BRAILLE_DOTS
        .iter()
        .filter(|(_, dr, _)| *dr == dot_row)
        .fold(0, |acc, (_, _, bit)| acc | bit)
}

fn cell_state(s0: Option<bool>, s1: Option<bool>) -> Option<bool> {
    s1.or(s0)
}

fn build_column_colors(
    states: &[Option<bool>],
    width: usize,
    charging_color: Color,
    default_color: Color,
) -> Vec<Color> {
    let dot_w = width * 2;
    let start = states.len().saturating_sub(dot_w);
    (0..width)
        .map(|col| {
            let i0 = start + col * 2;
            let i1 = i0 + 1;
            let state = cell_state(
                states.get(i0).copied().flatten(),
                states.get(i1).copied().flatten(),
            );
            if state == Some(true) {
                charging_color
            } else {
                default_color
            }
        })
        .collect()
}

fn render_braille_line(
    data: &[f64],
    width: usize,
    height: usize,
    y_min: f64,
    y_max: f64,
) -> Vec<String> {
    if width == 0 || height == 0 {
        return vec![];
    }
    let dot_w = width * 2;
    let dot_h = height * 4;
    let y_range = if (y_max - y_min).abs() < 1e-9 {
        1.0
    } else {
        y_max - y_min
    };

    let points: Vec<f64> = if data.len() > dot_w {
        data[data.len() - dot_w..].to_vec()
    } else {
        data.to_vec()
    };

    let mut grid = vec![vec![false; dot_h]; dot_w];

    let val_to_dy = |v: f64| -> usize {
        let n = ((v - y_min) / y_range).clamp(0.0, 1.0);
        ((1.0 - n) * (dot_h as f64 - 1.0)).round() as usize
    };

    let offset = dot_w - points.len();
    let mut prev_dy: Option<usize> = None;
    for (i, &v) in points.iter().enumerate() {
        if v.is_nan() {
            prev_dy = None;
            continue;
        }
        let x = offset + i;
        let dy = val_to_dy(v);
        if x < dot_w && dy < dot_h {
            grid[x][dy] = true;
        }
        if let Some(pdy) = prev_dy {
            if pdy != dy {
                let lo = pdy.min(dy);
                let hi = pdy.max(dy);
                if let Some(col) = grid.get_mut(x) {
                    for cell in col.iter_mut().take(hi + 1).skip(lo) {
                        *cell = true;
                    }
                }
            }
        }
        prev_dy = Some(dy);
    }

    let mut rows = Vec::with_capacity(height);
    for cr in 0..height {
        let mut line = String::with_capacity(width);
        for cc in 0..width {
            let mut code: u32 = 0;
            for &(dc, dr, bit) in &BRAILLE_DOTS {
                let dx = cc * 2 + dc;
                let dy = cr * 4 + dr;
                if dx < dot_w && dy < dot_h && grid[dx][dy] {
                    code |= bit;
                }
            }
            line.push(char::from_u32(BRAILLE_BASE + code).unwrap_or(' '));
        }
        rows.push(line);
    }
    rows
}

// ── formatting helpers ──────────────────────────────────────────────────────

fn fmt_time(seconds: u64) -> String {
    if seconds == 0 {
        return "N/A".to_string();
    }
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    format!("{h}h {m:02}m")
}

fn bar_str(pct: f64, width: usize) -> String {
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn auto_range(data: &[f64], floor: Option<f64>, ceil: Option<f64>) -> (f64, f64) {
    if data.is_empty() {
        return (floor.unwrap_or(0.0), ceil.unwrap_or(100.0));
    }
    let d_min = data
        .iter()
        .copied()
        .filter(|v| !v.is_nan())
        .fold(f64::INFINITY, f64::min);
    let d_max = data
        .iter()
        .copied()
        .filter(|v| !v.is_nan())
        .fold(f64::NEG_INFINITY, f64::max);
    if d_min.is_infinite() || d_max.is_infinite() {
        return (floor.unwrap_or(0.0), ceil.unwrap_or(100.0));
    }
    let span = d_max - d_min;

    let (mut y_min, mut y_max) = if span < 0.01 {
        let pad = (d_max.abs() * 0.1).max(1.0);
        (d_min - pad, d_max + pad)
    } else {
        (d_min - span * 0.2, d_max + span * 0.2)
    };

    if let Some(f) = floor {
        y_min = y_min.max(f);
    }
    if let Some(c) = ceil {
        y_max = y_max.min(c);
    }
    y_min = (y_min * 2.0).floor() / 2.0;
    y_max = (y_max * 2.0).ceil() / 2.0;
    (y_min, y_max)
}

fn approx_eq(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * (1.0 + a.abs().max(b.abs()))
}

fn normalize_guide_value(v: f64, step: f64) -> f64 {
    let snapped = (v / step).round() * step;
    if approx_eq(v, snapped) {
        snapped
    } else {
        v
    }
}

fn fixed_plot_height(avail_height: usize, intervals: usize) -> usize {
    if avail_height == 0 || intervals == 0 {
        return avail_height;
    }

    let row_step = avail_height.saturating_sub(1) / intervals;
    if row_step == 0 {
        avail_height
    } else {
        row_step * intervals + 1
    }
}

fn build_guide_rows(height: usize, y_min: f64, y_max: f64, step: f64) -> Vec<Option<GuideRow>> {
    if height == 0 {
        return Vec::new();
    }

    let mut rows = vec![None; height];
    let y_range = y_max - y_min;
    if y_range.abs() < 1e-9 || !step.is_finite() || step <= 0.0 {
        rows[0] = Some(GuideRow {
            value: y_max,
            braille_mask: braille_row_mask(0),
        });
        return rows;
    }

    let dot_h = height * 4;
    let eps = step.abs().max(1.0) * 1e-6;
    let mut values = Vec::new();
    values.push(y_max);

    let first_multiple = (y_min / step).ceil() * step;
    let last_multiple = (y_max / step).floor() * step;
    if first_multiple <= last_multiple + eps {
        let mut v = last_multiple;
        while v + eps >= first_multiple {
            values.push(normalize_guide_value(v, step).clamp(y_min, y_max));
            v -= step;
        }
    }

    values.push(y_min);

    for v in values {
        let n = ((y_max - v) / y_range).clamp(0.0, 1.0);
        let dot_idx = (n * dot_h.saturating_sub(1) as f64).round() as usize;
        let row = dot_idx / 4;
        if rows[row].is_none() {
            rows[row] = Some(GuideRow {
                value: v,
                braille_mask: braille_row_mask(dot_idx % 4),
            });
        }
    }

    rows
}

fn guide_label_decimals(v: f64, step: f64) -> usize {
    for decimals in 0..=3 {
        let scale = 10_f64.powi(decimals as i32);
        let scaled_v = v * scale;
        let scaled_step = step * scale;
        if approx_eq(scaled_v, scaled_v.round()) && approx_eq(scaled_step, scaled_step.round()) {
            return decimals;
        }
    }
    1
}

fn format_guide_label(v: f64, step: f64) -> String {
    let raw = match guide_label_decimals(v, step) {
        0 => format!("{v:.0}"),
        1 => format!("{v:.1}"),
        2 => format!("{v:.2}"),
        _ => format!("{v:.3}"),
    };
    format!("{raw:>5} ")
}

// ── graph rendering ─────────────────────────────────────────────────────────

fn render_graph(f: &mut Frame, area: Rect, data: &[f64], theme: &Theme, spec: GraphSpec<'_>) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(spec.color));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let current = spec
        .live_value
        .or_else(|| data.iter().rev().copied().find(|v| v.is_finite()))
        .unwrap_or(0.0);
    let (y_min, y_max) = if let (Some(floor), Some(ceil)) = (spec.floor, spec.ceil) {
        (floor, ceil)
    } else {
        auto_range(data, spec.floor, spec.ceil)
    };

    let mut hdr_spans = vec![
        Span::styled(
            format!(" {}: ", spec.title),
            Style::default().fg(spec.color),
        ),
        Span::styled(
            format!("{current:.1}{}", spec.unit),
            Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
    ];
    if spec.show_minmax {
        let d_min = data
            .iter()
            .copied()
            .filter(|v| !v.is_nan())
            .fold(f64::INFINITY, f64::min);
        let d_max = data
            .iter()
            .copied()
            .filter(|v| !v.is_nan())
            .fold(f64::NEG_INFINITY, f64::max);
        if d_min.is_finite() && d_max.is_finite() && (d_max - d_min).abs() > 0.01 {
            let val_style = Style::default().fg(theme.text).add_modifier(Modifier::BOLD);
            hdr_spans.push(Span::styled("  [", Style::default().fg(theme.dim)));
            hdr_spans.push(Span::styled(
                format!("Lo: {d_min:.1}{}  Hi: {d_max:.1}{}", spec.unit, spec.unit),
                val_style,
            ));
            hdr_spans.push(Span::styled("]", Style::default().fg(theme.dim)));
        }
    }
    let hdr_span = Line::from(hdr_spans);
    f.render_widget(Paragraph::new(hdr_span), Rect { height: 1, ..inner });

    let has_xaxis = spec.timestamps.is_some();
    let xaxis_h: u16 = if has_xaxis { 1 } else { 0 };

    let graph_area = Rect {
        x: inner.x,
        y: inner.y + 1,
        width: inner.width,
        height: inner.height.saturating_sub(1 + xaxis_h),
    };

    if graph_area.height == 0 {
        return;
    }

    let label_w: u16 = 6;
    let graph_w = graph_area.width.saturating_sub(label_w);
    if graph_w < 4 {
        return;
    }

    let mut plot_y = graph_area.y;
    let mut plot_height = graph_area.height as usize;
    if let GuideLines::Fixed(step) = spec.h_guides {
        let y_range = y_max - y_min;
        if y_range > 1e-9 && step.is_finite() && step > 0.0 {
            let intervals = ((y_range / step).round() as usize).max(1);
            let even_height = fixed_plot_height(plot_height, intervals);
            if even_height > 0 && even_height < plot_height {
                plot_y += ((plot_height - even_height) / 2) as u16;
                plot_height = even_height;
            }
        }
    }

    let plotted: Cow<'_, [f64]> =
        if spec.unit == "%" && spec.floor == Some(0.0) && spec.ceil == Some(100.0) {
            let dot_h = (plot_height as f64 * 4.0).max(1.0);
            let edge_pad = ((y_max - y_min) / dot_h).max(0.05);
            let lo = y_min + edge_pad;
            let hi = y_max - edge_pad;
            if lo < hi {
                Cow::Owned(
                    data.iter()
                        .map(|v| if v.is_finite() { v.clamp(lo, hi) } else { *v })
                        .collect(),
                )
            } else {
                Cow::Borrowed(data)
            }
        } else {
            Cow::Borrowed(data)
        };

    let rows = render_braille_line(
        plotted.as_ref(),
        graph_w as usize,
        plot_height,
        y_min,
        y_max,
    );

    // Build per-column colors from state_strip (charging = th.charging color).
    let col_colors: Option<Vec<Color>> = spec
        .state_strip
        .map(|states| build_column_colors(states, graph_w as usize, theme.charging, spec.color));

    // Resolve guide step size.
    let guide_step: Option<f64> = match spec.h_guides {
        GuideLines::None => None,
        GuideLines::Fixed(step) => Some(step),
        GuideLines::Auto(target) => {
            let y_range = y_max - y_min;
            if y_range < 1e-9 || target == 0 {
                None
            } else {
                let raw = y_range / target as f64;
                // Round up to a "nice" number: 0.5, 1, 2, 5, 10, 20, 50, ...
                let nice = [0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0];
                Some(nice.iter().copied().find(|&n| n >= raw).unwrap_or(raw))
            }
        }
    };

    // Compute guide values from the actual axis values so labels stay on the
    // requested steps even when row spacing is not perfectly even.
    if let Some(step) = guide_step {
        let guide_rows = build_guide_rows(rows.len(), y_min, y_max, step);
        for (i, row) in rows.iter().enumerate() {
            let y = plot_y + i as u16;
            if y >= plot_y + plot_height as u16 {
                break;
            }

            let guide_value = guide_rows.get(i).copied().flatten();
            let label = guide_value
                .map(|guide| format_guide_label(guide.value, step))
                .unwrap_or_else(|| "      ".to_string());
            let guide_style = guide_value.map(|_| Style::default().fg(theme.dim));
            let guide_mask = guide_value.map(|guide| guide.braille_mask);

            let mut spans = vec![Span::styled(label, Style::default().fg(theme.dim))];
            spans.extend(graph_row_spans(
                row,
                guide_style,
                guide_mask,
                spec.color,
                col_colors.as_deref(),
            ));
            f.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect {
                    x: graph_area.x,
                    y,
                    width: graph_area.width,
                    height: 1,
                },
            );
        }
    } else {
        // No guides — render all braille rows with edge guides only.
        for (i, row) in rows.iter().enumerate() {
            let y = plot_y + i as u16;
            if y >= plot_y + plot_height as u16 {
                break;
            }

            let is_edge = i == 0 || i + 1 == rows.len();
            let label = if i == 0 {
                format!("{y_max:>5.1} ")
            } else if i + 1 == rows.len() {
                format!("{y_min:>5.1} ")
            } else {
                "      ".to_string()
            };
            let guide_style = if is_edge {
                Some(Style::default().fg(theme.dim))
            } else {
                None
            };

            let mut spans = vec![Span::styled(label, Style::default().fg(theme.dim))];
            spans.extend(graph_row_spans(
                row,
                guide_style,
                None,
                spec.color,
                col_colors.as_deref(),
            ));
            f.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect {
                    x: graph_area.x,
                    y,
                    width: graph_area.width,
                    height: 1,
                },
            );
        }
    }

    // Timeline markers for state transitions (e.g. charger connect/disconnect).
    if let (Some(markers), Some(ts)) = (spec.markers, spec.timestamps) {
        if !markers.is_empty() && ts.len() >= 2 {
            let gw = graph_w as usize;
            let t0 = ts[0];
            let t1 = ts[ts.len() - 1].max(t0 + 1);
            let marker_y = graph_area.y + graph_area.height.saturating_sub(1);
            for (event_ts, is_connected) in markers {
                if *event_ts < t0 || *event_ts > t1 {
                    continue;
                }
                let n = (*event_ts - t0) as f64 / (t1 - t0) as f64;
                let pos = (n * (gw.saturating_sub(1) as f64)).round() as u16;
                let x = graph_area.x + label_w + pos;
                if x >= graph_area.x + graph_area.width
                    || marker_y >= graph_area.y + graph_area.height
                {
                    continue;
                }
                let (icon, style) = if *is_connected {
                    (
                        "󱐋",
                        Style::default()
                            .fg(theme.charging)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    (
                        "󰂎",
                        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                    )
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(icon, style))),
                    Rect {
                        x,
                        y: marker_y,
                        width: 1,
                        height: 1,
                    },
                );
            }
        }
    }
    if let Some(markers) = spec.live_markers {
        if !markers.is_empty() {
            let gw = graph_w as usize;
            let dot_w = gw * 2;
            let visible_start = data.len().saturating_sub(dot_w);
            let marker_y = graph_area.y + graph_area.height.saturating_sub(1);
            for (sample_idx, is_connected) in markers {
                if *sample_idx < visible_start || *sample_idx >= data.len() {
                    continue;
                }
                let dot_x = sample_idx.saturating_sub(visible_start);
                let pos = (dot_x / 2) as u16;
                let x = graph_area.x + label_w + pos;
                if x >= graph_area.x + graph_area.width
                    || marker_y >= graph_area.y + graph_area.height
                {
                    continue;
                }
                let (icon, style) = if *is_connected {
                    (
                        "󱐋",
                        Style::default()
                            .fg(theme.charging)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    (
                        "󰂎",
                        Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                    )
                };
                f.render_widget(
                    Paragraph::new(Line::from(Span::styled(icon, style))),
                    Rect {
                        x,
                        y: marker_y,
                        width: 1,
                        height: 1,
                    },
                );
            }
        }
    }

    // X-axis time labels — placed at full-hour boundaries.
    if let Some(ts) = spec.timestamps {
        if ts.len() >= 2 {
            let xaxis_y = graph_area.y + graph_area.height;
            let gw = graph_w as usize;
            let t0 = ts[0];
            let t1 = ts[ts.len() - 1].max(t0 + 1);
            let x_label_step_s = spec.x_label_step_s.max(3600);

            // Find first label boundary at or after t0.
            let first_hour = t0.div_ceil(x_label_step_s) * x_label_step_s;

            let mut label_buf = " ".repeat(gw);
            let mut hour = first_hour;
            while hour <= t1 {
                let n = (hour - t0) as f64 / (t1 - t0) as f64;
                let pos = (n * (gw.saturating_sub(1)) as f64).round() as usize;
                let label_text = crate::history::format_timestamp_short(hour);
                let start = pos.saturating_sub(2);
                if start + 5 <= gw {
                    label_buf.replace_range(start..start + 5, &label_text);
                }
                hour += x_label_step_s;
            }

            let spans = vec![
                Span::raw(" ".repeat(label_w as usize)),
                Span::styled(label_buf, Style::default().fg(theme.dim)),
            ];
            f.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect {
                    x: graph_area.x,
                    y: xaxis_y,
                    width: graph_area.width,
                    height: 1,
                },
            );
        }
    }
}

// ── main UI ─────────────────────────────────────────────────────────────────

pub fn draw(f: &mut Frame, app: &App, snapshot: &mut Option<crate::history::TimeframeData>) {
    let th = &app.theme;

    // Fill screen with theme background
    f.render_widget(Block::default().style(Style::default().bg(th.bg)), f.area());

    let main_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(18),
            Constraint::Length(15),
            Constraint::Length(1),
        ])
        .split(f.area());

    let top = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(36), Constraint::Min(40)])
        .split(main_layout[0]);

    // ── Left column ─────────────────────────────────────────────────────
    let left_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(18),
            Constraint::Length(5),
            Constraint::Length(2 + app.temps.len() as u16),
            Constraint::Min(0),
        ])
        .split(top[0]);

    // Battery info
    if let Some(ref b) = app.bat {
        let bar = bar_str(b.capacity, 22);
        let wear = if b.energy_design_wh > 0.0 {
            ((1.0 - b.energy_full_wh / b.energy_design_wh) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let time_str = if b.status == "Discharging" && b.time_to_empty_s > 0 {
            format!("  Time left:  {}\n", fmt_time(b.time_to_empty_s))
        } else if b.status == "Charging" && b.time_to_full_s > 0 {
            format!("  Time full:  {}\n", fmt_time(b.time_to_full_s))
        } else {
            String::new()
        };

        let power_label = if b.charging {
            "Charge rate"
        } else {
            "Power draw"
        };
        let bar_color = if b.charging { th.charging } else { th.charge };
        let status_color = if b.charging { th.charging } else { th.text };

        let mut bat_lines: Vec<Line> = Vec::new();
        bat_lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(&bar, Style::default().fg(bar_color)),
            Span::styled(
                format!(" {:.1}%", b.capacity),
                Style::default().fg(th.text).add_modifier(Modifier::BOLD),
            ),
        ]));
        bat_lines.push(Line::from(""));
        bat_lines.push(Line::from(vec![
            Span::styled("  Status:     ", Style::default().fg(th.text)),
            Span::styled(
                &b.status,
                Style::default()
                    .fg(status_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        bat_lines.push(Line::from(Span::styled(
            format!("  {power_label}: {:.2} W", b.power_w),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Voltage:    {:.2} V", b.voltage_v),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Current:    {:.3} A", b.current_a),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Temp:       {:.1} °C", b.temp_c),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(""));
        bat_lines.push(Line::from(Span::styled(
            format!("  Health:     {}", b.health),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Cycles:     {}", b.cycle_count),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Wear:       {wear:.1}%"),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!(
                "  Capacity:   {:.1} / {:.1} Wh",
                b.energy_now_wh, b.energy_full_wh
            ),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Design:     {:.1} Wh", b.energy_design_wh),
            Style::default().fg(th.text),
        )));
        if !time_str.is_empty() {
            bat_lines.push(Line::from(Span::styled(
                time_str.trim_end().to_string(),
                Style::default().fg(th.text),
            )));
        }
        bat_lines.push(Line::from(Span::styled(
            format!("  Model:      {}", b.model),
            Style::default().fg(th.text),
        )));
        bat_lines.push(Line::from(Span::styled(
            format!("  Mfg date:   {}", b.mfg_date),
            Style::default().fg(th.text),
        )));

        let block = Block::default()
            .title(" Battery ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(th.border));
        f.render_widget(Paragraph::new(bat_lines).block(block), left_layout[0]);
    } else {
        let block = Block::default()
            .title(" Battery ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(th.border));
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  No battery detected.",
                Style::default().fg(th.dim),
            )),
            Line::from(Span::styled(
                "  Running in system-power mode.",
                Style::default().fg(th.dim),
            )),
        ];
        f.render_widget(Paragraph::new(lines).block(block), left_layout[0]);
    }

    // Charger info
    if let Some(ref c) = app.charger {
        let mut charger_lines: Vec<Line> = Vec::new();
        let ac_str = if c.ac_online {
            if c.power_limit_w > 0.0 {
                format!("Connected ({:.0} W)", c.power_limit_w)
            } else {
                "Connected".to_string()
            }
        } else {
            "Disconnected".to_string()
        };
        charger_lines.push(Line::from(Span::styled(
            format!("  AC:       {ac_str}"),
            Style::default().fg(th.text),
        )));
        for port in &c.ports {
            if port.online {
                charger_lines.push(Line::from(vec![
                    Span::styled(
                        format!("  Source {}: {} (", port.index, port.usb_type),
                        Style::default().fg(th.text),
                    ),
                    Span::styled(
                        "● Online",
                        Style::default().fg(th.online).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(")", Style::default().fg(th.text)),
                ]));
            } else {
                charger_lines.push(Line::from(Span::styled(
                    format!("  Source {}: {} (Offline)", port.index, port.usb_type),
                    Style::default().fg(th.dim),
                )));
            }
        }
        let block = Block::default()
            .title(" Charger ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(th.border));
        f.render_widget(Paragraph::new(charger_lines).block(block), left_layout[1]);
    } else {
        let block = Block::default()
            .title(" Charger ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(th.border));
        let lines = vec![Line::from(Span::styled(
            "  No external power source data.",
            Style::default().fg(th.dim),
        ))];
        f.render_widget(Paragraph::new(lines).block(block), left_layout[1]);
    }

    // Temperature sensors
    {
        let temp_lines: Vec<Line> = app
            .temps
            .iter()
            .map(|(label, val)| {
                let short: String = label.chars().take(18).collect();
                Line::from(Span::styled(
                    format!(" {short:<18} {val:>4.1}°"),
                    Style::default().fg(th.text),
                ))
            })
            .collect();
        let block = Block::default()
            .title(" Temperatures ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(th.border));
        f.render_widget(Paragraph::new(temp_lines).block(block), left_layout[2]);
    }

    // ── Right column: graphs ────────────────────────────────────────────
    let right_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Percentage(40),
            Constraint::Percentage(20),
        ])
        .split(top[1]);

    let power_title = "Battery Power";
    let power_color = th.power;
    let live_states: Vec<Option<bool>> = app.ac_hist.iter().copied().collect();
    let live_power_markers = transition_markers_from_states(&live_states);

    let use_history = app.history_enabled && app.timeframe != Timeframe::Live;

    if use_history {
        // Graph width in braille dots = graph_w * 2; use that as bucket count.
        // Must match render_graph's dot_w: inner_width(= widget_width - 2 borders) - label_w(6).
        let graph_w = right_layout[0].width.saturating_sub(2 + 6) as usize;
        let num_buckets = (graph_w * 2).max(10);
        let anchor_now = app.history_anchor.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        });
        // Timeframe changes and explicit refreshes clear this cache in the event loop.
        if snapshot
            .as_ref()
            .is_some_and(|tf| tf.timestamps.len() != num_buckets)
        {
            *snapshot = None;
        }
        let tf = snapshot.get_or_insert_with(|| {
            query_timeframe_at(
                &app.history,
                app.timeframe,
                num_buckets,
                &app.sleep_log,
                anchor_now,
            )
        });
        let ts = if tf.timestamps.is_empty() {
            None
        } else {
            Some(tf.timestamps.as_slice())
        };
        let x_label_step_s = if app.timeframe == Timeframe::Hour24 {
            2 * 3600
        } else {
            3600
        };
        // Live values for header display
        let (live_cap, live_pow, live_tmp) = app
            .bat
            .as_ref()
            .map(|b| (Some(b.capacity), Some(b.power_w), Some(b.temp_c)))
            .unwrap_or((None, None, None));
        render_graph(
            f,
            right_layout[0],
            &tf.capacity,
            th,
            GraphSpec {
                title: "Charge",
                unit: "%",
                color: th.charge,
                floor: Some(0.0),
                ceil: Some(100.0),
                timestamps: ts,
                show_minmax: false,
                live_value: live_cap,
                markers: None,
                live_markers: None,
                state_strip: None,
                h_guides: GuideLines::Fixed(10.0),
                x_label_step_s,
            },
        );
        render_graph(
            f,
            right_layout[1],
            &tf.power,
            th,
            GraphSpec {
                title: power_title,
                unit: "W",
                color: power_color,
                floor: Some(0.0),
                ceil: None,
                timestamps: ts,
                show_minmax: true,
                live_value: live_pow,
                markers: None,
                live_markers: None,
                state_strip: Some(tf.ac_state.as_slice()),
                h_guides: GuideLines::Auto(5),
                x_label_step_s,
            },
        );
        render_graph(
            f,
            right_layout[2],
            &tf.temp,
            th,
            GraphSpec {
                title: "Temp",
                unit: "°C",
                color: th.temp,
                floor: None,
                ceil: None,
                timestamps: ts,
                show_minmax: false,
                live_value: live_tmp,
                markers: None,
                live_markers: None,
                state_strip: None,
                h_guides: GuideLines::None,
                x_label_step_s,
            },
        );
    } else {
        let charge: Vec<f64> = app.charge_hist.iter().copied().collect();
        let power: Vec<f64> = app.power_hist.iter().copied().collect();
        let temp: Vec<f64> = app.temp_hist.iter().copied().collect();
        render_graph(
            f,
            right_layout[0],
            &charge,
            th,
            GraphSpec {
                title: "Charge",
                unit: "%",
                color: th.charge,
                floor: Some(0.0),
                ceil: Some(100.0),
                timestamps: None,
                show_minmax: false,
                live_value: None,
                markers: None,
                live_markers: None,
                state_strip: None,
                h_guides: GuideLines::Fixed(10.0),
                x_label_step_s: 3600,
            },
        );
        render_graph(
            f,
            right_layout[1],
            &power,
            th,
            GraphSpec {
                title: power_title,
                unit: "W",
                color: power_color,
                floor: Some(0.0),
                ceil: None,
                timestamps: None,
                show_minmax: true,
                live_value: None,
                markers: None,
                live_markers: Some(live_power_markers.as_slice()),
                state_strip: Some(live_states.as_slice()),
                h_guides: GuideLines::Auto(5),
                x_label_step_s: 3600,
            },
        );
        render_graph(
            f,
            right_layout[2],
            &temp,
            th,
            GraphSpec {
                title: "Temp",
                unit: "°C",
                color: th.temp,
                floor: None,
                ceil: None,
                timestamps: None,
                show_minmax: false,
                live_value: None,
                markers: None,
                live_markers: None,
                state_strip: None,
                h_guides: GuideLines::None,
                x_label_step_s: 3600,
            },
        );
    }

    // ── Bottom: app / process power table ──────────────────────────────
    let bd = &app.power_breakdown;
    let proc_power_enabled = bd.total_power_w.is_some();
    let entity_title = match app.group_mode {
        GroupMode::App => "Top Apps",
        GroupMode::Process => "Top Processes",
    };
    let interval_s = app.interval.as_secs_f64();
    let interval_label = if (interval_s - interval_s.round()).abs() < 0.05 {
        format!("{:.0}s", interval_s)
    } else {
        format!("{:.1}s", interval_s)
    };
    let title_breakdown = if let Some(tot_w) = bd.total_power_w {
        let on_ac = app
            .bat
            .as_ref()
            .is_none_or(|b| b.charging || b.status != "Discharging");
        let tot_tag = match (bd.source, on_ac) {
            (PowerSourceKind::SmcSystem, true) => format!("System {tot_w:.2} W (AC)"),
            (PowerSourceKind::SocPackage | PowerSourceKind::RaplPackage, _) => {
                format!("SoC {tot_w:.2} W")
            }
            _ => format!("Total {tot_w:.2} W"),
        };
        let cpu_part = bd
            .cpu_power_w
            .map(|w| format!(" · CPU {w:.2} W"))
            .unwrap_or_default();
        let gpu_part = if bd.gpu_available {
            bd.gpu_power_w
                .map(|w| format!(" · GPU {w:.2} W"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        format!(" {entity_title} ({interval_label} · {tot_tag}{cpu_part}{gpu_part}) ")
    } else {
        format!(" {entity_title} (last {interval_label}) ")
    };

    let proc_block = Block::default()
        .title(title_breakdown)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(th.border));
    let proc_inner = proc_block.inner(main_layout[1]);
    f.render_widget(proc_block, main_layout[1]);

    let proc_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(2), Constraint::Length(1)])
        .split(proc_inner);

    let hdr_style = Style::default()
        .fg(th.bg)
        .bg(th.border)
        .add_modifier(Modifier::BOLD);
    let (id_hdr, name_hdr) = match app.group_mode {
        GroupMode::App => (" PID / #", "App"),
        GroupMode::Process => (" PID", "Process"),
    };
    let col_widths = [
        Constraint::Length(9),
        Constraint::Length(32),
        Constraint::Length(9),
        Constraint::Length(8),
        Constraint::Length(12),
    ];
    let header = Row::new(vec![
        Cell::from(id_hdr).style(hdr_style),
        Cell::from(name_hdr).style(hdr_style),
        Cell::from("  CPU %").style(hdr_style),
        Cell::from(" GPU %").style(hdr_style),
        Cell::from("   Power").style(hdr_style),
    ])
    .style(Style::default().bg(th.border));

    let fmt_power_cell = |w_opt: Option<f64>, is_proc: bool| -> String {
        match w_opt {
            Some(w) if is_proc && w < 0.001 => " <0.001 W".to_string(),
            Some(w) if w < 0.10 => format!(" ~{w:>5.3} W"),
            Some(w) => format!(" ~{w:>5.2} W"),
            None => "    n/a".to_string(),
        }
    };

    // Dynamically fit rows to the exact live table height (minus 1 header row) so
    // `System / display & hardware` is always the final visible row and never clipped.
    let avail_data_rows = proc_layout[0].height.saturating_sub(1) as usize;
    let visible_procs = build_visible_rows(
        &app.procs,
        bd.total_power_w,
        avail_data_rows.max(2),
        app.group_mode,
    );

    let rows: Vec<Row> = visible_procs
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let row_bg = if i % 2 == 1 { th.stripe } else { th.bg };
            let s = if p.is_system() {
                Style::default().fg(th.dim).bg(row_bg)
            } else {
                Style::default().fg(th.text).bg(row_bg)
            };
            let id_col = match p.kind {
                RowKind::SystemBaseline => String::new(),
                RowKind::KernelRollup => "    kern".to_string(),
                RowKind::OtherRollup => format!(" {:>6}p", p.proc_count),
                RowKind::Normal => {
                    if app.group_mode == GroupMode::App && p.proc_count > 1 {
                        format!(" {:>6}p", p.proc_count)
                    } else {
                        format!(" {:>7}", p.pid)
                    }
                }
            };
            let cpu_pct = if p.is_system() {
                "    --".to_string()
            } else {
                format!("{:>6.1}%", p.cpu_pct)
            };
            let gpu_pct = if p.is_system() || !bd.gpu_available {
                "   --".to_string()
            } else {
                format!("{:>5.1}%", p.gpu_pct)
            };
            let power_est = fmt_power_cell(p.est_power_w, p.is_process_entry());
            Row::new(vec![
                Cell::from(id_col).style(s),
                Cell::from(p.name.clone()).style(s),
                Cell::from(cpu_pct).style(s),
                Cell::from(gpu_pct).style(s),
                Cell::from(power_est).style(s),
            ])
        })
        .collect();

    let table = Table::new(rows, col_widths).header(header);
    f.render_widget(table, proc_layout[0]);

    let total_cpu: f64 = visible_procs
        .iter()
        .filter(|p| p.is_process_entry())
        .map(|p| p.cpu_pct)
        .sum();
    let total_gpu: f64 = visible_procs
        .iter()
        .filter(|p| p.is_process_entry())
        .map(|p| p.gpu_pct)
        .sum();
    let total_power: Option<f64> = if proc_power_enabled {
        Some(
            visible_procs
                .iter()
                .filter(|p| p.is_process_entry())
                .filter_map(|p| p.est_power_w)
                .sum(),
        )
    } else {
        None
    };
    let sum_style = Style::default().fg(th.text).add_modifier(Modifier::DIM);
    let summary_label = if proc_power_enabled {
        match app.group_mode {
            GroupMode::App => format!(
                "Shown draw ({} apps, {} procs)",
                bd.active_apps, bd.active_processes
            ),
            GroupMode::Process => {
                format!("Shown draw ({} processes)", bd.active_processes)
            }
        }
    } else if app.bat.as_ref().is_some_and(|b| b.charging) {
        "Power est. unavailable while charging".to_string()
    } else {
        "Power est. unavailable".to_string()
    };
    let sum_gpu_str = if bd.gpu_available {
        format!("{:>5.1}%", total_gpu)
    } else {
        "   --".to_string()
    };
    let summary_row = Row::new(vec![
        Cell::from("").style(sum_style),
        Cell::from(summary_label).style(sum_style),
        Cell::from(format!("{:>6.1}%", total_cpu)).style(sum_style),
        Cell::from(sum_gpu_str).style(sum_style),
        Cell::from(
            total_power
                .map(|w| fmt_power_cell(Some(w), false))
                .unwrap_or_default(),
        )
        .style(sum_style),
    ]);
    let summary_table = Table::new(vec![summary_row], col_widths);
    f.render_widget(summary_table, proc_layout[1]);

    // ── Footer ──────────────────────────────────────────────────────────
    let theme_name = THEME_NAMES[app.theme_idx];
    let mut footer_spans = vec![
        Span::styled(
            " q",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Quit  ", Style::default().fg(th.dim)),
        Span::styled(
            "+/-",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" Speed ({:.1}s)  ", app.interval.as_secs_f64()),
            Style::default().fg(th.dim),
        ),
        Span::styled(
            "g",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" Group [{}]  ", app.group_mode.label()),
            Style::default().fg(th.dim),
        ),
        Span::styled(
            "t",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" Theme [{theme_name}]  "),
            Style::default().fg(th.dim),
        ),
        Span::styled(
            "s",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" Sleep Log", Style::default().fg(th.dim)),
    ];
    if app.history_enabled {
        footer_spans.push(Span::styled(
            "  h",
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ));
        footer_spans.push(Span::styled(" History [", Style::default().fg(th.dim)));
        footer_spans.push(Span::styled(
            app.timeframe.label(),
            Style::default().fg(th.text).add_modifier(Modifier::BOLD),
        ));
        footer_spans.push(Span::styled("]", Style::default().fg(th.dim)));
        if app.timeframe != Timeframe::Live {
            footer_spans.push(Span::styled(
                "  r",
                Style::default().fg(th.text).add_modifier(Modifier::BOLD),
            ));
            footer_spans.push(Span::styled(" Refresh", Style::default().fg(th.dim)));
            footer_spans.push(Span::styled("  (Frozen)", Style::default().fg(th.dim)));
        }
    }
    let footer = Line::from(footer_spans);
    f.render_widget(Paragraph::new(footer), main_layout[2]);

    // ── Theme picker overlay ────────────────────────────────────────────
    if app.picker_open {
        let area = f.area();
        let list_h = (THEME_NAMES.len() as u16 + 2).min(area.height);
        let list_w: u16 = 26;
        let x = area.width.saturating_sub(list_w) / 2;
        let y = area.height.saturating_sub(list_h) / 2;
        let popup = Rect::new(x, y, list_w.min(area.width), list_h);

        f.render_widget(ratatui::widgets::Clear, popup);

        let inner_h = list_h.saturating_sub(2) as usize;
        let scroll = if app.picker_cursor >= inner_h {
            app.picker_cursor - inner_h + 1
        } else {
            0
        };

        let mut lines: Vec<Line> = Vec::new();
        for (i, &name) in THEME_NAMES.iter().enumerate().skip(scroll).take(inner_h) {
            let marker = if i == app.theme_idx { "● " } else { "  " };
            let style = if i == app.picker_cursor {
                Style::default()
                    .fg(th.text)
                    .bg(th.border)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(th.text)
            };
            lines.push(Line::from(Span::styled(
                format!("{marker}{name:<20}"),
                style,
            )));
        }

        let block = Block::default()
            .title(" Theme ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(th.border))
            .style(Style::default().bg(th.bg));
        f.render_widget(Paragraph::new(lines).block(block), popup);
    }

    // ── Sleep log overlay ───────────────────────────────────────────────
    if app.sleep_log_open {
        let area = f.area();
        let popup_h = area.height.saturating_sub(4).min(22);
        let popup_w = area.width.saturating_sub(8).min(88);
        let x = (area.width.saturating_sub(popup_w)) / 2;
        let y = (area.height.saturating_sub(popup_h)) / 2;
        let popup = Rect::new(x, y, popup_w, popup_h);

        f.render_widget(ratatui::widgets::Clear, popup);

        let inner_h = popup_h.saturating_sub(2) as usize;
        let hdr_lines = 3usize;
        let data_h = inner_h.saturating_sub(hdr_lines);

        if app.sleep_log.is_empty() {
            let block = Block::default()
                .title(" Sleep Log ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(th.border))
                .style(Style::default().bg(th.bg));
            let msg = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "  No sleep events recorded yet.",
                    Style::default().fg(th.dim),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "  Sleep events are detected automatically when",
                    Style::default().fg(th.dim),
                )),
                Line::from(Span::styled(
                    "  the system wakes from suspend (s2idle).",
                    Style::default().fg(th.dim),
                )),
            ];
            f.render_widget(Paragraph::new(msg).block(block), popup);
        } else {
            let total_events = app.sleep_log.len();
            let events: Vec<&crate::sleep::SleepEvent> = app
                .sleep_log
                .iter()
                .rev()
                .filter(|ev| ev.duration_s >= SLEEP_LOG_MIN_DURATION_S)
                .collect();
            let hidden_count = total_events.saturating_sub(events.len());
            let max_scroll = events.len().saturating_sub(data_h);
            let scroll = app.sleep_log_scroll.min(max_scroll);

            let mut lines: Vec<Line> = Vec::new();

            let hdr_style = Style::default()
                .fg(th.text)
                .bg(th.stripe)
                .add_modifier(Modifier::BOLD);
            //        " YYYY-MM-DD HH:MM"  "  XXh XXm"  "  XX.X%"  "  XX.X%"  "  XX.X%"  "  X.XX%"  "  X.XXXW "
            lines.push(Line::from(vec![
                Span::styled(format!(" {:<17}", "Woke up"), hdr_style),
                Span::styled(format!("  {:>7}", "Dur"), hdr_style),
                Span::styled(format!("  {:>6}", "Before"), hdr_style),
                Span::styled(format!("  {:>6}", "After"), hdr_style),
                Span::styled(format!("  {:>7}", "Net Δ"), hdr_style),
                Span::styled(format!("  {:>7}", "Δ%/hr"), hdr_style),
                Span::styled(format!("  {:>7} ", "Avg W"), hdr_style),
            ]));
            lines.push(Line::from(Span::styled(
                "─".repeat(popup_w.saturating_sub(2) as usize),
                Style::default().fg(th.dim),
            )));
            lines.push(Line::from(Span::styled(
                format!("  Note: sessions <30m are hidden ({hidden_count} hidden)"),
                Style::default().fg(th.dim),
            )));

            if events.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "  No sleep sessions >= 30m yet.",
                    Style::default().fg(th.dim),
                )));
            } else {
                for (i, ev) in events.iter().skip(scroll).take(data_h).enumerate() {
                    let row_bg = if i % 2 == 1 { th.stripe } else { th.bg };
                    let s = Style::default().fg(th.text).bg(row_bg);
                    let delta_style = match ev.direction() {
                        crate::sleep::SleepDirection::Charging => {
                            Style::default().fg(th.online).bg(row_bg)
                        }
                        crate::sleep::SleepDirection::Discharging => {
                            Style::default().fg(th.temp).bg(row_bg)
                        }
                        crate::sleep::SleepDirection::Flat => {
                            Style::default().fg(th.dim).bg(row_bg)
                        }
                    };
                    let rate_style = match ev.direction() {
                        crate::sleep::SleepDirection::Charging => {
                            Style::default().fg(th.charging).bg(row_bg)
                        }
                        crate::sleep::SleepDirection::Discharging => {
                            Style::default().fg(th.power).bg(row_bg)
                        }
                        crate::sleep::SleepDirection::Flat => {
                            Style::default().fg(th.dim).bg(row_bg)
                        }
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!(" {:<17}", ev.time_str()), s),
                        Span::styled(format!("  {:>7}", ev.duration_str()), s),
                        Span::styled(format!("  {:>5.1}%", ev.cap_before), s),
                        Span::styled(format!("  {:>5.1}%", ev.cap_after), s),
                        Span::styled(format!("  {:+6.1}%", ev.net_pct()), delta_style),
                        Span::styled(format!("  {:+6.2}%", ev.net_pct_per_hour()), rate_style),
                        Span::styled(format!("  {:+6.3}W ", ev.avg_net_power_w()), rate_style),
                    ]));
                }
            }

            let title = format!(
                " Sleep Log ({} shown, {} total) ",
                events.len(),
                total_events
            );
            let block = Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(th.border))
                .style(Style::default().bg(th.bg));
            f.render_widget(Paragraph::new(lines).block(block), popup);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_plot_height_keeps_even_spacing_without_using_all_rows() {
        assert_eq!(fixed_plot_height(12, 10), 11);
        assert_eq!(fixed_plot_height(25, 10), 21);
    }

    #[test]
    fn fixed_guides_keep_step_aligned_values() {
        let values: Vec<f64> = build_guide_rows(11, 0.0, 100.0, 10.0)
            .into_iter()
            .flatten()
            .map(|guide| guide.value)
            .collect();

        assert!(!values.is_empty());
        assert!(values
            .iter()
            .all(|v| approx_eq(*v, (*v / 10.0).round() * 10.0)));
        assert!(values.iter().any(|v| approx_eq(*v, 100.0)));
        assert!(values.iter().any(|v| approx_eq(*v, 0.0)));
    }

    #[test]
    fn guide_labels_preserve_required_precision() {
        assert_eq!(format_guide_label(100.0, 10.0), "  100 ");
        assert_eq!(format_guide_label(19.5, 5.0), " 19.5 ");
        assert_eq!(format_guide_label(0.5, 0.5), "  0.5 ");
    }

    #[test]
    fn braille_code_parses_blank_and_braille_cells() {
        assert_eq!(braille_code('\u{2800}'), Some(0));
        assert_eq!(braille_code('\u{2813}'), Some(0x13));
    }

    #[test]
    fn cell_state_prefers_later_sample() {
        assert_eq!(cell_state(Some(false), Some(true)), Some(true));
        assert_eq!(cell_state(Some(true), Some(false)), Some(false));
        assert_eq!(cell_state(Some(true), None), Some(true));
    }

    #[test]
    fn graph_wins_when_cell_contains_data() {
        let spans = graph_row_spans(
            "\u{2801}",
            Some(Style::default()),
            Some(0),
            Color::Green,
            None,
        );
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "\u{2801}");
    }

    #[test]
    fn draw_renders_all_process_rows_and_system_baseline_without_clipping() {
        use crate::power::{PowerBreakdown, PowerSourceKind, ProcRow, RowKind};
        use ratatui::backend::TestBackend;
        use std::collections::VecDeque;
        use std::time::Duration;

        let procs: Vec<ProcRow> = (1..=13)
            .map(|i| ProcRow {
                pid: 1000 + i,
                proc_count: if i == 1 { 12 } else { 2 },
                name: format!("app-{i}"),
                cpu_pct: 50.0 / i as f64,
                gpu_pct: if i == 1 { 18.5 } else { 0.0 },
                est_power_w: Some(2.6 / i as f64),
                kind: RowKind::Normal,
            })
            .collect();

        let app = App {
            bat: None,
            charger: None,
            temps: Vec::new(),
            procs,
            power_breakdown: PowerBreakdown {
                source: PowerSourceKind::SmcSystem,
                total_power_w: Some(12.50),
                cpu_power_w: Some(6.10),
                gpu_power_w: Some(2.15),
                system_baseline_w: Some(4.25),
                gpu_available: true,
                active_apps: 13,
                active_processes: 28,
            },
            group_mode: GroupMode::App,
            sensors: Vec::new(),
            charge_hist: VecDeque::new(),
            power_hist: VecDeque::new(),
            temp_hist: VecDeque::new(),
            volt_hist: VecDeque::new(),
            ac_hist: VecDeque::new(),
            interval: Duration::from_secs(3),
            tick: 2,
            theme_idx: 0,
            theme: Theme::from_name("catppuccin"),
            picker_open: false,
            picker_cursor: 0,
            last_suspend: None,
            last_capacity: 0.0,
            last_energy_wh: 0.0,
            sleep_log: Vec::new(),
            sleep_log_open: false,
            sleep_log_scroll: 0,
            history_enabled: false,
            history: Vec::new(),
            timeframe: Timeframe::Live,
            history_anchor: None,
            battery_path: None,
            ac_path: None,
            port_paths: Vec::new(),
        };

        // Test even at a compact 33-line terminal height (like a tiled laptop split)
        let backend = TestBackend::new(100, 33);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut snapshot = None;
        terminal.draw(|f| draw(f, &app, &mut snapshot)).unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("Top Apps (3s · System 12.50 W (AC) · CPU 6.10 W · GPU 2.15 W)"));
        assert!(rendered.contains("12p"));
        assert!(rendered.contains("app-1"));
        assert!(rendered.contains("Other apps ("));
        assert!(rendered.contains("System / display & hardware"));
        assert!(rendered.contains("Shown draw (13 apps, 28 procs)"));
        assert!(rendered.contains("Group [Apps]"));
    }
}
