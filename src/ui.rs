use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Cell, Clear, Gauge, Paragraph, Row, Sparkline, Table, Tabs, Wrap,
};
use ratatui::Frame;

use crate::app::{App, ConfirmState, Field, InputState, SortKey, Tab};
use crate::metrics::SourceKind;
use crate::module::{self, ModuleSpec, Section};

pub fn draw(frame: &mut Frame, app: &mut App) {
    let chunks = if app.is_filtered() {
        Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(frame.area())
    } else {
        Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(frame.area())
    };

    draw_header(frame, app, chunks[0]);
    let (body, footer) = if app.is_filtered() {
        (chunks[1], chunks[2])
    } else {
        draw_tabs(frame, app, chunks[1]);
        (chunks[2], chunks[3])
    };
    match app.tab {
        Tab::Dashboard => draw_dashboard(frame, app, body),
        Tab::Requests => draw_requests(frame, app, body),
        Tab::System => draw_process(frame, app, body),
        Tab::Settings => draw_settings(frame, app, body),
    }
    draw_footer(frame, app, footer);

    if let Some(input) = &app.input {
        draw_input(frame, input);
    }
    if let Some(confirm) = &app.confirm {
        draw_confirm(frame, confirm);
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let backend = app
        .config
        .backends
        .get(app.config.active)
        .cloned()
        .unwrap_or_default_backend();
    let state = if app.monitoring {
        Span::styled("● Monitoring", Style::default().fg(Color::Green))
    } else {
        Span::styled("○ Paused", Style::default().fg(Color::Yellow))
    };
    let mut line = vec![
        Span::styled(
            format!(" {} ", backend.name),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(backend.url.clone(), Style::default().fg(Color::Cyan)),
        Span::raw("  "),
        state,
        Span::raw("  "),
        Span::styled(
            format!(
                "{} · {} ({}) · {}",
                backend.mode.label(),
                app.source.label(),
                app.precision.label(),
                app.service.label()
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ];
    if let Some(model) = app
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.model.clone())
        .or_else(|| {
            if backend.model.is_empty() {
                None
            } else {
                Some(backend.model.clone())
            }
        })
    {
        line.push(Span::raw("  "));
        line.push(Span::styled(model, Style::default().fg(Color::DarkGray)));
    }
    if let Some(err) = &app.error {
        line.push(Span::raw("  "));
        line.push(Span::styled(
            format!("Connection failed: {err}"),
            Style::default().fg(Color::Red),
        ));
    } else if let Some((msg, _)) = &app.status {
        line.push(Span::raw("  "));
        line.push(Span::styled(msg.clone(), Style::default().fg(Color::Yellow)));
    }
    frame.render_widget(
        Paragraph::new(Line::from(line)).block(Block::bordered().title(" ct2mon ")),
        area,
    );
}

fn draw_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let index = match app.tab {
        Tab::Dashboard => 0,
        Tab::Requests => 1,
        Tab::System => 2,
        Tab::Settings => 3,
    };
    let tabs = Tabs::new(vec![" Dashboard ", " Requests ", " Processes ", " Settings "])
        .select(index)
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, area);
}

fn draw_dashboard(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.dashboard_rows();
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "No modules selected.\n\
                 Set dashboard.rows (one list per screen row) or dashboard.modules\n\
                 in the config file, or run `ct2mon --list-modules`.",
            )
            .block(Block::bordered().title(" Dashboard ")),
            area,
        );
        return;
    }

    // A height of 0 means the row does not fit on this screen: it still gets a
    // zero-height area, which keeps the remaining rows aligned.
    let heights = module::row_heights(&rows, area.height);
    let constraints: Vec<Constraint> = heights
        .iter()
        .map(|&height| Constraint::Length(height))
        .collect();
    let areas = Layout::vertical(constraints).split(area);
    for (row, cell) in rows.iter().zip(areas.iter()) {
        draw_row(frame, app, row, *cell);
    }
}

/// Draw one dashboard row: its modules sit side by side in the configured
/// order and share the row height. A row with a single module uses the whole
/// area, which is what `ct2mon cpu graph` and a one-row layout rely on.
fn draw_row(frame: &mut Frame, app: &App, row: &module::ModuleRow, area: Rect) {
    if row.modules.len() == 1 {
        draw_module(frame, app, row.modules[0], area);
        return;
    }
    let weights: Vec<u32> = row
        .modules
        .iter()
        .map(|module| cell_weight(module.section))
        .collect();
    let total: u32 = weights.iter().sum();
    let constraints: Vec<Constraint> = weights
        .iter()
        .map(|&weight| Constraint::Ratio(weight, total))
        .collect();
    let cells = Layout::horizontal(constraints).split(area);
    for (cell, module) in cells.iter().zip(row.modules.iter()) {
        draw_module(frame, app, module, *cell);
    }
}

/// Relative width of a module inside a row. Token modules hold four cards or
/// two charts, so they need more room than a gauge or a text panel.
fn cell_weight(section: Section) -> u32 {
    match section {
        Section::TokenCards | Section::TokenCharts => 2,
        Section::Graph | Section::Text => 1,
    }
}

fn draw_module(frame: &mut Frame, app: &App, module: &'static ModuleSpec, area: Rect) {
    match module.section {
        Section::Graph => draw_graph_module(frame, app, module, area),
        Section::TokenCards => draw_token_cards(frame, app, area),
        Section::TokenCharts => draw_token_charts(frame, app, area),
        Section::Text => draw_text_module(frame, app, module, area),
    }
}

fn draw_graph_module(frame: &mut Frame, app: &App, module: &'static ModuleSpec, area: Rect) {
    let sys = &app.system;
    match module.id {
        "memory-graph" => {
            let ratio = ratio(sys.mem_used_mb, sys.mem_total_mb);
            let label = format!(
                "{:.1} / {:.1} GiB  {:.0}%",
                sys.mem_used_mb as f64 / 1024.0,
                sys.mem_total_mb as f64 / 1024.0,
                ratio * 100.0
            );
            draw_gauge(frame, area, module.title, ratio, label, Color::Cyan);
        }
        "swap-graph" => {
            let ratio = ratio(sys.swap_used_mb, sys.swap_total_mb);
            let label = format!(
                "{:.1} / {:.1} GiB  {:.0}%",
                sys.swap_used_mb as f64 / 1024.0,
                sys.swap_total_mb as f64 / 1024.0,
                ratio * 100.0
            );
            draw_gauge(frame, area, module.title, ratio, label, Color::Yellow);
        }
        "disk-graph" => {
            let ratio = ratio(sys.sys_used_mb, sys.sys_total_mb);
            let label = format!(
                "{:.1} / {:.1} GiB  {:.0}%",
                sys.sys_used_mb as f64 / 1024.0,
                sys.sys_total_mb as f64 / 1024.0,
                ratio * 100.0
            );
            draw_gauge(frame, area, module.title, ratio, label, Color::Blue);
        }
        "cpu-graph" => {
            let ratio = (sys.cpu_pct / 100.0).clamp(0.0, 1.0);
            let label = format!(
                "{:.1}%   load {:.2}/{:.2}",
                sys.cpu_pct, sys.load1, sys.load5
            );
            draw_gauge(frame, area, module.title, ratio, label, Color::Green);
        }
        "gpu0-graph" | "gpu1-graph" | "gpu2-graph" => {
            let index = match module.id {
                "gpu0-graph" => 0,
                "gpu1-graph" => 1,
                _ => 2,
            };
            let color = match index {
                0 => Color::Magenta,
                1 => Color::LightMagenta,
                _ => Color::LightRed,
            };
            match sys.gpus.iter().find(|gpu| gpu.index == index) {
                Some(gpu) => {
                    let ratio = (gpu.busy_pct.unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
                    let label = match gpu.busy_pct {
                        Some(value) => format!("{value:.1}%"),
                        None => "no busy counter".to_string(),
                    };
                    draw_gauge(frame, area, module.title, ratio, label, color);
                }
                None => draw_gauge(
                    frame,
                    area,
                    module.title,
                    0.0,
                    "not detected".to_string(),
                    color,
                ),
            }
        }
        _ => {}
    }
}

fn ratio(used: u64, total: u64) -> f64 {
    if total > 0 {
        (used as f64 / total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn draw_gauge(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    ratio: f64,
    label: String,
    color: Color,
) {
    frame.render_widget(
        Gauge::default()
            .block(Block::bordered().title(format!(" {title} ")))
            .gauge_style(Style::default().fg(color))
            .ratio(ratio)
            .label(label),
        area,
    );
}

fn draw_token_cards(frame: &mut Frame, app: &App, area: Rect) {
    let cards = Layout::horizontal([
        Constraint::Ratio(1, 4),
        Constraint::Ratio(1, 4),
        Constraint::Ratio(1, 4),
        Constraint::Ratio(1, 4),
    ])
    .split(area);

    let p50 = app.snapshot.as_ref().map(|s| s.latency_p50_ms).unwrap_or(0.0);
    let p95 = app.snapshot.as_ref().map(|s| s.latency_p95_ms).unwrap_or(0.0);
    let errors = app.snapshot.as_ref().map(|s| s.errors).unwrap_or(0);
    let requests = app.snapshot.as_ref().map(|s| s.requests).unwrap_or(0);
    let in_flight = app.snapshot.as_ref().map(|s| s.in_flight).unwrap_or(0);
    let err_rate = if requests > 0 {
        errors as f64 / requests as f64 * 100.0
    } else {
        0.0
    };

    let window = rate_window_label(app);
    // Precision is always shown so a non-live source is never presented as if
    // it were. `est.` marks token counts that are estimates, not measured.
    let precision = app.precision.label();
    let estimate = if app.proxy_estimated || app.source == SourceKind::Capture {
        " · est."
    } else {
        ""
    };
    draw_card(
        frame,
        cards[0],
        "Input rate",
        &format!("{:.1}", app.in_tps),
        &format!("tok/s · {window} · {precision}{estimate}"),
        Color::Cyan,
    );
    draw_card(
        frame,
        cards[1],
        "Output rate",
        &format!("{:.1}", app.out_tps),
        &format!("tok/s · {window} · {precision}{estimate}"),
        Color::Green,
    );
    let queued = app
        .snapshot
        .as_ref()
        .and_then(|s| s.queued)
        .filter(|value| *value > 0);
    let concurrency = match queued {
        Some(waiting) => format!("{in_flight} run · {waiting} queued"),
        None => "in-flight".to_string(),
    };
    draw_card(
        frame,
        cards[2],
        "Concurrency",
        &format!("{in_flight}"),
        &concurrency,
        Color::Magenta,
    );
    draw_card(
        frame,
        cards[3],
        "Latency / Errors",
        &format!("{p50:.0}/{p95:.0}"),
        &format!("ms · err {errors} ({err_rate:.1}%)"),
        Color::Yellow,
    );
}

fn draw_token_charts(frame: &mut Frame, app: &App, area: Rect) {
    // Two sparklines side by side, unless the row is too narrow for that:
    // then they stack inside the cell.
    let charts = if area.width >= 56 {
        Layout::horizontal([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)]).split(area)
    } else {
        Layout::vertical([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)]).split(area)
    };
    let take = app.samples.len().min(60);
    let mut input_data: Vec<u64> = app
        .samples
        .iter()
        .rev()
        .take(take)
        .rev()
        .map(|s| (s.in_tps * 10.0) as u64)
        .collect();
    if input_data.is_empty() {
        input_data.push(0);
    }
    let mut output_data: Vec<u64> = app
        .samples
        .iter()
        .rev()
        .take(take)
        .rev()
        .map(|s| (s.out_tps * 10.0) as u64)
        .collect();
    if output_data.is_empty() {
        output_data.push(0);
    }

    let engine_in = app
        .engine_in_tps
        .map(|value| format!(" · prefill {:.0}", value))
        .unwrap_or_default();
    let engine_out = app
        .engine_out_tps
        .map(|value| format!(" · decode {:.0}", value))
        .unwrap_or_default();
    let cached = app
        .cached_tps
        .map(|value| format!(" · cached {:.0}", value))
        .unwrap_or_default();

    frame.render_widget(
        Sparkline::default()
            .block(Block::bordered().title(format!(" Input tok/s (last 60s){engine_in} ")))
            .data(&input_data)
            .style(Style::default().fg(Color::Cyan)),
        charts[0],
    );
    frame.render_widget(
        Sparkline::default()
            .block(Block::bordered().title(format!(
                " Output tok/s (last 60s){engine_out}{cached} "
            )))
            .data(&output_data)
            .style(Style::default().fg(Color::Green)),
        charts[1],
    );
}

fn draw_card(frame: &mut Frame, area: Rect, title: &str, value: &str, unit: &str, color: Color) {
    let text = Text::from(vec![
        Line::from(Span::styled(
            value.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(unit.to_string(), Style::default().fg(Color::DarkGray))),
    ]);
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::bordered().title(format!(" {title} ")))
            .alignment(ratatui::layout::Alignment::Center),
        area,
    );
}

fn rate_window_label(app: &App) -> String {
    if app.rate_window <= 0.0 {
        return "no samples".to_string();
    }
    // `/slots` polls every 250 ms, which would read "0s window"; sub-second
    // spans are spelled in milliseconds instead.
    if app.rate_window < 1.0 {
        return format!("{:.0}ms window", app.rate_window * 1000.0);
    }
    format!("{:.0}s window", app.rate_window)
}

fn draw_requests(frame: &mut Frame, app: &App, area: Rect) {
    let header = Row::new(vec!["Time", "Endpoint", "Route", "In", "Out", "Latency", "Status"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let mut rows: Vec<Row> = Vec::new();
    for item in app.activity.iter().take(40) {
        let status_style = if item.status >= 400 {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::Green)
        };
        let aggregate = item.endpoint == "aggregate";
        rows.push(Row::new(vec![
            Cell::from(fmt_clock(item.ts)),
            Cell::from(item.endpoint.clone()),
            Cell::from(item.route.clone()),
            Cell::from(item.input_tokens.to_string()),
            Cell::from(item.output_tokens.to_string()),
            Cell::from(format!("{:.0}", item.duration_ms)),
            Cell::from(Span::styled(
                if aggregate { "Σ".to_string() } else { item.status.to_string() },
                status_style,
            )),
        ]));
    }
    if rows.is_empty() {
        let note = match app.source {
            SourceKind::Stats => "No requests recorded yet",
            SourceKind::Prometheus => {
                "This server exports totals only: rows are token deltas between polls (Σ)"
            }
            SourceKind::StatsDelta => "This /stats endpoint has no request log: rows are total deltas",
            SourceKind::Probe => "Waiting for the next speed probe (Settings: o to change cadence)",
            SourceKind::Proxy => {
                "Proxy running: point the client base_url at the proxy (Settings: X to change listen)"
            }
            SourceKind::Slots => "No generation on any slot yet (live counter)",
            SourceKind::Capture => "Capturing plaintext HTTP to this port only; send a chat request",
            SourceKind::ModelsOnly => "Server exports no usage: set a model (Settings: M) and probe mode (m)",
        };
        rows.push(Row::new(vec![
            Cell::from("-"),
            Cell::from(note),
            Cell::from(""),
            Cell::from(""),
            Cell::from(""),
            Cell::from(""),
            Cell::from(""),
        ]));
    }
    let widths = [
        Constraint::Length(9),
        Constraint::Length(30),
        Constraint::Length(14),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(8),
        Constraint::Length(6),
    ];
    let title = format!(" Token activity · {} ", app.source.label());
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .block(Block::bordered().title(title));
    frame.render_widget(table, area);
}

fn draw_process(frame: &mut Frame, app: &mut App, area: Rect) {
    let gpu_height = (app.system.gpus.len().max(1) as u16 + 2).min(5);
    let parts = Layout::vertical([Constraint::Length(gpu_height), Constraint::Min(8)]).split(area);

    let mut gpu_lines = Vec::new();
    for gpu in &app.system.gpus {
        let busy = gpu
            .busy_pct
            .map(|v| format!("{v:.0}%"))
            .unwrap_or_else(|| "-".into());
        let vram = match (gpu.vram_used_mb, gpu.vram_total_mb) {
            (Some(used), Some(total)) => format!("{used}/{total} MB"),
            _ => "-".into(),
        };
        let temp = gpu
            .temp_c
            .map(|v| format!("{v:.0}°C"))
            .unwrap_or_else(|| "-".into());
        let power = fmt_gpu_power(gpu);
        gpu_lines.push(Line::from(format!(
            "GPU{}  {busy}  VRAM {vram}  {temp}  {power}",
            gpu.index
        )));
    }
    if gpu_lines.is_empty() {
        gpu_lines.push(Line::from("No GPU detected"));
    }
    frame.render_widget(
        Paragraph::new(Text::from(gpu_lines)).block(Block::bordered().title(" GPU ")),
        parts[0],
    );

    // Copy the table settings before the mutable borrow below: the sorted
    // list holds references into the app's process data.
    let proc_selected = app.proc_selected;
    let sort_key = app.sort_key;
    let sort_desc = app.sort_desc;
    let filter = app.filter.clone();
    let proc_ms = app.config.proc_ms;
    let filtered = app.filtered_sorted();
    let visible = parts[1].height.saturating_sub(3) as usize;
    let offset = if visible > 0 && proc_selected >= visible {
        proc_selected + 1 - visible
    } else {
        0
    };

    let headers = [
        "PID", "USER", "CPU%", "MEM%", "RSS", "GPU0", "GPU1", "GPU2", "NET", "READ", "WRITE",
        "COMMAND",
    ];
    let sort_col = match sort_key {
        SortKey::Pid => 0,
        SortKey::User => 1,
        SortKey::Cpu => 2,
        SortKey::Mem => 3,
        SortKey::Rss => 4,
        SortKey::Gpu0 => 5,
        SortKey::Gpu1 => 6,
        SortKey::Gpu2 => 7,
        SortKey::Net => 8,
        SortKey::Read => 9,
        SortKey::Write => 10,
        SortKey::Name => 11,
    };
    let arrow = if sort_desc { "▼" } else { "▲" };
    let header_cells = headers
        .iter()
        .enumerate()
        .map(|(index, title)| {
            let text = if index == sort_col {
                format!("{title}{arrow}")
            } else {
                title.to_string()
            };
            let style = if index == sort_col {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::BOLD)
            };
            Cell::from(Span::styled(text, style))
        })
        .collect::<Vec<_>>();
    let header = Row::new(header_cells);

    let mut rows: Vec<Row> = Vec::new();
    for (index, proc_info) in filtered.iter().skip(offset).take(visible).enumerate() {
        let selected = offset + index == proc_selected;
        let gpu_text = |value: Option<f64>| {
            value
                .map(|v| format!("{v:.0}%"))
                .unwrap_or_else(|| "-".into())
        };
        let cmd = if proc_info.cmd.chars().count() > 48 {
            proc_info.cmd.chars().take(48).collect::<String>()
        } else {
            proc_info.cmd.clone()
        };
        let mut row = Row::new(vec![
            Cell::from(proc_info.pid.to_string()),
            Cell::from(proc_info.user.clone()),
            Cell::from(format!("{:.1}", proc_info.cpu_pct)),
            Cell::from(format!("{:.1}", proc_info.mem_pct)),
            Cell::from(format!("{}M", proc_info.rss_mb)),
            Cell::from(gpu_text(proc_info.gpu_pct[0])),
            Cell::from(gpu_text(proc_info.gpu_pct[1])),
            Cell::from(gpu_text(proc_info.gpu_pct[2])),
            Cell::from(fmt_rate(proc_info.net_bps)),
            Cell::from(fmt_rate(proc_info.read_bps)),
            Cell::from(fmt_rate(proc_info.write_bps)),
            Cell::from(cmd),
        ]);
        if selected {
            row = row.style(Style::default().bg(Color::DarkGray));
        }
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(Row::new(vec![
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("-"),
            Cell::from("No matching processes"),
        ]));
    }

    let widths = [
        Constraint::Length(7),
        Constraint::Length(10),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(7),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Min(16),
    ];
    let title = if filter.is_empty() {
        format!(
            " Processes · sort by {} {} · s sort  r reverse  / filter  k kill  t stop  every {} ms ",
            sort_key.label(),
            arrow,
            proc_ms
        )
    } else {
        format!(
            " Processes · filter \"{}\" · sort by {} {}  k kill  t stop  every {} ms ",
            filter,
            sort_key.label(),
            arrow,
            proc_ms
        )
    };
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .block(Block::bordered().title(title));
    frame.render_widget(table, parts[1]);
}

fn draw_text_module(
    frame: &mut Frame,
    app: &App,
    module: &'static ModuleSpec,
    area: Rect,
) {
    let lines = match module.id {
        "memory-txt" => panel_memory(app),
        "network-txt" => panel_network(app),
        "disk-txt" => panel_disk(app),
        "cpu-txt" => panel_cpu(app),
        "gpu-txt" => panel_gpu(app, area.height.saturating_sub(2) as usize),
        "top-txt" => panel_top(app),
        _ => vec![Line::from("Unknown module")],
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(Block::bordered().title(format!(" {} ", module.title))),
        area,
    );
}

fn panel_memory(app: &App) -> Vec<Line<'static>> {
    let sys = &app.system;
    let ram_pct = if sys.mem_total_mb > 0 {
        sys.mem_used_mb as f64 / sys.mem_total_mb as f64 * 100.0
    } else {
        0.0
    };
    let swap_pct = if sys.swap_total_mb > 0 {
        sys.swap_used_mb as f64 / sys.swap_total_mb as f64 * 100.0
    } else {
        0.0
    };
    let ram_free_mb = sys.mem_total_mb.saturating_sub(sys.mem_used_mb);
    vec![
        Line::from(format!(
            "RAM used   {:.1} / {:.1} GiB  {ram_pct:.0}%",
            sys.mem_used_mb as f64 / 1024.0,
            sys.mem_total_mb as f64 / 1024.0
        )),
        Line::from(format!("RAM free   {}", fmt_mb(ram_free_mb))),
        Line::from(format!(
            "Swap used  {}  {swap_pct:.0}%",
            fmt_mb(sys.swap_used_mb)
        )),
        Line::from(format!("Swap free  {}", fmt_mb(sys.swap_free_mb))),
        Line::from(format!("Swap total {}", fmt_mb(sys.swap_total_mb))),
    ]
}

fn panel_network(app: &App) -> Vec<Line<'static>> {
    let sys = &app.system;
    let mut lines = vec![
        Line::from(format!("Download   {}", fmt_rate(sys.net_rx_bps))),
        Line::from(format!("Upload     {}", fmt_rate(sys.net_tx_bps))),
        Line::from(format!("Total down {}", fmt_bytes(sys.net_rx_total))),
        Line::from(format!("Total up   {}", fmt_bytes(sys.net_tx_total))),
    ];
    for (iface, ip) in sys.net_addrs.iter().take(2) {
        lines.push(Line::from(format!("{iface}  {ip}")));
    }
    lines
}

fn panel_disk(app: &App) -> Vec<Line<'static>> {
    let sys = &app.system;
    let sys_pct = if sys.sys_total_mb > 0 {
        sys.sys_used_mb as f64 / sys.sys_total_mb as f64 * 100.0
    } else {
        0.0
    };
    let home_pct = if sys.home_total_mb > 0 {
        sys.home_used_mb as f64 / sys.home_total_mb as f64 * 100.0
    } else {
        0.0
    };
    vec![
        Line::from(format!("Read       {}", fmt_rate(sys.disk_read_bps))),
        Line::from(format!("Write      {}", fmt_rate(sys.disk_write_bps))),
        Line::from(format!(
            "System     {:.1} / {:.1} GiB  {sys_pct:.0}%",
            sys.sys_used_mb as f64 / 1024.0,
            sys.sys_total_mb as f64 / 1024.0
        )),
        Line::from(format!("  free     {}", fmt_mb(sys.sys_free_mb))),
        Line::from(format!(
            "Home       {:.1} / {:.1} GiB  {home_pct:.0}%",
            sys.home_used_mb as f64 / 1024.0,
            sys.home_total_mb as f64 / 1024.0
        )),
        Line::from(format!("  free     {}", fmt_mb(sys.home_free_mb))),
    ]
}

fn panel_cpu(app: &App) -> Vec<Line<'static>> {
    let sys = &app.system;
    vec![
        Line::from(format!("Usage      {:.1}%", sys.cpu_pct)),
        Line::from(format!(
            "Freq       {:.1} / {:.1} GHz",
            sys.cpu_freq_avg_ghz, sys.cpu_freq_max_current_ghz
        )),
        Line::from(format!(
            "Temp       {}",
            sys.cpu_temp_c
                .map(|v| format!("{v:.1} °C"))
                .unwrap_or_else(|| "-".into())
        )),
        Line::from(format!("Load       {:.2} / {:.2}", sys.load1, sys.load5)),
        Line::from(format!(
            "Service    {:.1}%  {} MB",
            sys.proc_cpu_pct, sys.proc_rss_mb
        )),
    ]
}

fn panel_gpu(app: &App, height: usize) -> Vec<Line<'static>> {
    let sys = &app.system;
    let gpus: Vec<&crate::system::GpuInfo> = (0..3)
        .filter_map(|index| sys.gpus.iter().find(|gpu| gpu.index == index))
        .collect();
    if gpus.is_empty() {
        return vec![Line::from("No GPU detected")];
    }

    // Use the roomy per-metric block when it fits, otherwise compact to two
    // lines per GPU so the default dashboard grid does not cut off values.
    let verbose = height >= gpus.len() * 3;
    let compact = height >= gpus.len() * 2;
    let mut lines = Vec::new();
    for gpu in &gpus {
        let busy = gpu
            .busy_pct
            .map(|v| format!("{v:.0}%"))
            .unwrap_or_else(|| "-".into());
        let vram = match (gpu.vram_used_mb, gpu.vram_total_mb) {
            (Some(used), Some(total)) => format!("{used}/{total}M"),
            _ => "-".into(),
        };
        let power = fmt_gpu_power(gpu);

        if verbose {
            lines.push(Line::from(format!(
                "GPU{}  {busy}  {vram}",
                gpu.index
            )));
            lines.push(Line::from(format!(
                "  PPT {power}  Temp {}  mem {}",
                fmt_temp(gpu.temp_c),
                fmt_temp(gpu.mem_temp_c)
            )));
            lines.push(Line::from(format!(
                "  Freq {}  Mem freq {}  Fan 1 {}",
                fmt_freq(gpu.freq_mhz),
                fmt_freq(gpu.mem_freq_mhz),
                fmt_fan(gpu.fan_rpm)
            )));
        } else if compact {
            lines.push(Line::from(format!(
                "GPU{}  {busy}  {vram}  PPT {power}",
                gpu.index
            )));
            lines.push(Line::from(format!(
                "  Temp {}  mem {}  Freq {}  Mem {}  Fan {}",
                fmt_temp(gpu.temp_c),
                fmt_temp(gpu.mem_temp_c),
                fmt_freq(gpu.freq_mhz),
                fmt_freq(gpu.mem_freq_mhz),
                fmt_fan(gpu.fan_rpm)
            )));
        } else {
            lines.push(Line::from(format!(
                "GPU{}  {busy}  {vram}  PPT {power}  Temp {}  mem {}  Freq {}  Mem {}  Fan {}",
                gpu.index,
                fmt_temp(gpu.temp_c),
                fmt_temp(gpu.mem_temp_c),
                fmt_freq(gpu.freq_mhz),
                fmt_freq(gpu.mem_freq_mhz),
                fmt_fan(gpu.fan_rpm)
            )));
        }
    }

    // Mention missing card indices when there is spare room.
    for index in 0..3 {
        if lines.len() >= height {
            break;
        }
        if !sys.gpus.iter().any(|gpu| gpu.index == index) {
            lines.push(Line::from(format!("GPU{index}  not detected")));
        }
    }
    lines
}

fn panel_top(app: &App) -> Vec<Line<'static>> {
    let mut procs: Vec<&crate::proc::ProcInfo> = app.procs.iter().collect();
    procs.sort_by(|a, b| {
        b.cpu_pct
            .partial_cmp(&a.cpu_pct)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.rss_mb.cmp(&a.rss_mb))
    });
    if procs.is_empty() {
        return vec![Line::from("No process data")];
    }
    procs
        .into_iter()
        .take(5)
        .map(|proc_info| {
            let command = proc_info
                .cmd
                .split_whitespace()
                .next()
                .unwrap_or(&proc_info.cmd);
            let name = command.rsplit('/').next().unwrap_or(command);
            let name: String = name.chars().take(24).collect();
            Line::from(format!(
                "{:>5.1}% {:>7}M  {}",
                proc_info.cpu_pct, proc_info.rss_mb, name
            ))
        })
        .collect()
}

fn draw_settings(frame: &mut Frame, app: &App, area: Rect) {
    let parts = Layout::vertical([Constraint::Min(8), Constraint::Length(17)]).split(area);
    let header = Row::new(vec!["", "Name", "Address", "API Key", "Source"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let rows: Vec<Row> = app
        .config
        .backends
        .iter()
        .enumerate()
        .map(|(index, backend)| {
            let active = if index == app.config.active { "●" } else { " " };
            let style = if index == app.selected {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };
            let source = if index == app.config.active {
                format!(
                    "{} ({}, {})",
                    backend.mode.label(),
                    app.source.label(),
                    app.precision.label()
                )
            } else {
                backend.mode.label().to_string()
            };
            Row::new(vec![
                Cell::from(active),
                Cell::from(backend.name.clone()),
                Cell::from(backend.url.clone()),
                Cell::from(mask_key(&backend.api_key)),
                Cell::from(source),
            ])
            .style(style)
        })
        .collect();
    let widths = [
        Constraint::Length(2),
        Constraint::Length(14),
        Constraint::Min(24),
        Constraint::Length(18),
        Constraint::Length(28),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .block(Block::bordered().title(" Backends "));
    frame.render_widget(table, parts[0]);

    let mut help = vec![
        Line::from("↑/↓ select   Enter activate   a add   d delete"),
        Line::from("u URL   k Key   n Name   p poll interval (ms)   P process page interval (ms)"),
        Line::from("m source: auto/proxy/slots/metrics/capture/stats/probe   M model"),
        Line::from("  auto picks the most precise: slots > metrics > stats > capture"),
        Line::from("s pause/resume   e export CSV   q minimize   Esc / Q quit"),
        Line::from("x proxy on/off   X proxy listen address"),
        Line::from("c open config file in $VISUAL/$EDITOR (re-read on close)"),
        Line::from("dashboard layout: config.json -> dashboard.rows (one list per screen row)"),
        Line::from("or dashboard.modules, which derives the rows automatically"),
        Line::from("modules: memory/swap/disk/cpu/gpu graphs, token cards/history, *-txt panels"),
        Line::from(Span::styled(
            format!(
                " {} · poll {} ms · probe every {} ms ({} tokens)",
                if app.source_note.is_empty() {
                    app.source.label().to_string()
                } else {
                    app.source_note.clone()
                },
                app.config.poll_ms,
                app.config.probe_ms,
                app.config.probe_tokens
            ),
            Style::default().fg(Color::Cyan),
        )),
        Line::from(Span::styled(
            format!(" Config: {}  (c opens it)", crate::config::config_path().display()),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    let active_url = app
        .config
        .backends
        .get(app.config.active)
        .map(|backend| backend.url.clone())
        .unwrap_or_default();
    let (proxy_line, proxy_color) = match app.proxy.as_ref() {
        Some(proxy) => (
            format!(
                "proxy ON {} -> {} · {} · client base_url {}",
                proxy.listen,
                active_url,
                if app.config.proxy.include_usage {
                    "exact streaming usage"
                } else {
                    "estimated streaming usage"
                },
                proxy.base_url()
            ),
            Color::Green,
        ),
        None => (
            format!(
                "proxy OFF · listen {} (x start, X change)",
                app.config.proxy.listen
            ),
            Color::DarkGray,
        ),
    };
    help.push(Line::from(Span::styled(proxy_line, Style::default().fg(proxy_color))));
    if app.engine_in_tps.is_some() || app.engine_out_tps.is_some() {
        let engine_in = app
            .engine_in_tps
            .map(|v| format!("{:.1}", v))
            .unwrap_or_else(|| "-".into());
        let engine_out = app
            .engine_out_tps
            .map(|v| format!("{:.1}", v))
            .unwrap_or_else(|| "-".into());
        help.push(Line::from(Span::styled(
            format!(
                " engine busy-time rate: in {engine_in} tok/s · out {engine_out} tok/s"
            ),
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(
        Paragraph::new(Text::from(help)).block(Block::bordered().title(" Keys ")),
        parts[1],
    );
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let mode = if app.monitoring {
        "monitoring: on (s pause)"
    } else {
        "monitoring: off (s start)"
    };
    let hint = if app.is_filtered() {
        "Esc close  s pause  e export CSV"
    } else {
        match app.tab {
            Tab::System => "s sort  r reverse  / filter  ↑↓ scroll  k kill  t stop",
            Tab::Settings => "↑↓ select  Enter activate  a/d/u/k/n/p/P/m/M/o  x proxy  X listen  c config",
            _ => "Tab switch  1-4 pages  e export CSV",
        }
    };
    let line = Line::from(vec![
        Span::styled(" q minimize ", Style::default().fg(Color::Black).bg(Color::DarkGray)),
        Span::raw(format!("  Esc/Q quit   {}   {}", hint, mode)),
    ]);
    frame.render_widget(Paragraph::new(line).block(Block::bordered()), area);
}

fn draw_input(frame: &mut Frame, input: &InputState) {
    let area = centered_rect(60, 20, frame.area());
    frame.render_widget(Clear, area);
    let title = match input.field {
        Field::Url => " Edit URL ",
        Field::Key => " Edit API Key ",
        Field::Name => " Edit name ",
        Field::Model => " Model for speed probes (blank = first model from /v1/models) ",
        Field::Poll => " Poll interval (ms, 200-10000) ",
        Field::Proc => " Process page interval (ms, 1000-15000) ",
        Field::Probe => " Probe interval (ms, 2000-120000) ",
        Field::ProxyListen => " Proxy listen address (host:port, e.g. 127.0.0.1:8090) ",
        Field::Filter => " Filter processes (empty = all) ",
    };
    let text = Text::from(vec![
        Line::from(input.buffer.clone()),
        Line::from(""),
        Line::from(Span::styled(
            "Enter save   Esc cancel",
            Style::default().fg(Color::DarkGray),
        )),
    ]);
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::bordered().title(title))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// Confirmation prompt for killing/stopping a process (System page, `k`/`t`).
fn draw_confirm(frame: &mut Frame, confirm: &ConfirmState) {
    let area = centered_rect(60, 25, frame.area());
    frame.render_widget(Clear, area);
    let action = if confirm.force { "Kill" } else { "Stop" };
    let signal = if confirm.force { "SIGKILL" } else { "SIGTERM" };
    let cmd = if confirm.cmd.chars().count() > 40 {
        format!("{}…", confirm.cmd.chars().take(40).collect::<String>())
    } else {
        confirm.cmd.clone()
    };
    let text = Text::from(vec![
        Line::from(format!(
            "{action} process {} ({cmd})?",
            confirm.pid
        )),
        Line::from(""),
        Line::from(Span::styled(
            format!("sends {signal}   y/Enter confirm   n/Esc cancel"),
            Style::default().fg(Color::DarkGray),
        )),
    ]);
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::bordered().title(format!(" {action} process ")))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    let horizontal = Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1]);
    horizontal[1]
}

fn fmt_mb(mb: u64) -> String {
    if mb >= 1024 {
        format!("{:.1} GiB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MiB")
    }
}

fn fmt_gpu_power(gpu: &crate::system::GpuInfo) -> String {
    match gpu.power_w {
        Some(value) if gpu.power_is_average => format!("{value:.1}W avg"),
        Some(value) => format!("{value:.1}W"),
        None => "-".into(),
    }
}

fn fmt_temp(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.1} °C"))
        .unwrap_or_else(|| "-".into())
}

fn fmt_freq(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.0} MHz"))
        .unwrap_or_else(|| "-".into())
}

fn fmt_fan(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.0} RPM"))
        .unwrap_or_else(|| "-".into())
}

fn fmt_rate(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.1} MiB/s", bps / 1024.0 / 1024.0)
    } else if bps >= 1024.0 {
        format!("{:.1} KiB/s", bps / 1024.0)
    } else {
        format!("{bps:.0} B/s")
    }
}

fn fmt_bytes(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.1} GiB", bytes as f64 / GB)
    } else if bytes as f64 >= MB {
        format!("{:.1} MiB", bytes as f64 / MB)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

fn fmt_clock(ts: f64) -> String {
    let secs = ts as u64 + 8 * 3600;
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

fn mask_key(key: &str) -> String {
    if key.len() <= 6 {
        "*".repeat(key.len())
    } else {
        format!("{}***{}", &key[..3], &key[key.len() - 3..])
    }
}

trait DefaultBackend {
    fn unwrap_or_default_backend(self) -> crate::config::Backend;
}

impl DefaultBackend for Option<crate::config::Backend> {
    fn unwrap_or_default_backend(self) -> crate::config::Backend {
        self.unwrap_or_else(|| crate::config::Backend {
            name: "none".into(),
            url: "-".into(),
            api_key: String::new(),
            mode: crate::config::Mode::Auto,
            model: String::new(),
        })
    }
}
