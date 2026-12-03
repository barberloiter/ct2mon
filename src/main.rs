mod api;
mod app;
mod capture;
mod config;
mod metrics;
mod proc;
mod proxy;
mod system;
mod ui;

use std::io;

use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

fn main() -> io::Result<()> {
    if let Some(arg) = std::env::args().nth(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("ct2mon {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                eprintln!("unknown argument: {other}\n");
                print_help();
                std::process::exit(2);
            }
        }
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = app::App::new();
    let result = app.run(&mut terminal);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn print_help() {
    println!(
        "ct2mon {} - Linux resource and token rate monitor",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    println!("Usage: ct2mon [--help] [--version]");
    println!();
    println!("Keys:");
    println!("  1-4 / Tab   switch pages");
    println!("  s           pause/resume polling (on Dashboard/Settings)");
    println!("  e           export the last 60 samples to ~/ct2mon-<ts>.csv");
    println!("  q           quit");
    println!();
    println!("Settings page keys:");
    println!("  up/down     select a backend, Enter activates it");
    println!("  a / d       add / delete a backend");
    println!("  u / k / n   edit URL / API key / name");
    println!("  p           polling interval in ms (200-10000)");
    println!("  m           cycle the rate source: auto -> stats -> metrics -> probe");
    println!("  M           model name used by the speed probe");
    println!("  o           probe interval in ms (2000-120000)");
    println!("  x           start/stop the built-in reverse proxy");
    println!("  X           proxy listen address (host:port)");
    println!();
    println!("Token monitoring:");
    println!("  Open Settings (4), set the backend URL and API key.");
    println!("  Any OpenAI-compatible server works. ct2mon reads, in order of preference:");
    println!("    1. GET /slots   llama.cpp live per-token progress (needs no --metrics)");
    println!("    2. GET /metrics Prometheus counters (llama.cpp, vLLM, SGLang, TGI, ...)");
    println!("       rates are computed by differencing successive scrapes");
    println!("    3. GET /stats   ct2 statistics schema with per-second buckets");
    println!("    4. capture      reconstruct counts from plaintext HTTP SSE traffic (needs root)");
    println!("    5. probe        small POST /v1/chat/completions requests, only when mode is probe");
    println!("  A reverse proxy (x) counts usage of every request that passes through it,");
    println!("  which works with servers that export nothing at all.");
    println!();
    println!("Dashboard panels (config.json -> dashboard.panels):");
    println!("  memory network disk cpu gpu top");
    println!("  dashboard.max_columns: 1-6, panels are laid out evenly");
    println!();
    println!("Config file:");
    println!("  {}", config::config_path().display());
}
