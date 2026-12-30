mod api;
mod app;
mod capture;
mod config;
mod instance;
mod metrics;
mod module;
mod proc;
mod proxy;
mod system;
mod ui;
mod wm;

use std::io;

use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen, SetTitle,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use wm::TERMINAL_TITLE;

fn main() -> io::Result<()> {
    let mut selectors = Vec::new();
    let mut allow_multiple = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("ct2mon {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--list-modules" => {
                print_modules();
                return Ok(());
            }
            "--allow-multiple" => allow_multiple = true,
            other if other.starts_with('-') => {
                eprintln!("unknown argument: {other}\n");
                print_help();
                std::process::exit(2);
            }
            other => selectors.push(other.to_string()),
        }
    }

    let selection = match module::select_modules(&selectors) {
        Ok(selection) => selection,
        Err(err) => {
            eprintln!("{err}");
            eprintln!("run `ct2mon --list-modules` to list the available modules");
            std::process::exit(2);
        }
    };

    // Only one monitor instance runs at a time: a second launch says so and exits,
    // which is what lets the Ctrl+Shift+Esc shortcut raise the window instead of
    // opening a competing monitor. `--allow-multiple` opts out.
    let _instance = if allow_multiple {
        None
    } else {
        match instance::acquire()? {
            instance::Acquire::Acquired(lock) => Some(lock),
            instance::Acquire::AlreadyRunning { pid, path } => {
                let holder = match pid {
                    Some(pid) => format!("pid {pid}"),
                    None => "another process".to_string(),
                };
                eprintln!("ct2mon is already running ({holder}).");
                eprintln!("Its window is already open; run ct2mon --allow-multiple to start a second one.");
                eprintln!("lock: {}", path.display());
                std::process::exit(1);
            }
        }
    };

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    // Name the window so the desktop launcher can find and raise it (see
    // packaging/ct2mon-launch) instead of opening a second terminal.
    execute!(stdout, SetTitle(TERMINAL_TITLE))?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = app::App::new(selection);
    let result = app.run(&mut terminal);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    result
}

fn print_modules() {
    println!("{:<14} {:<8} {:<6} {}", "ID", "FAMILY", "VIEW", "TITLE");
    for module in module::all() {
        println!(
            "{:<14} {:<8} {:<6} {}",
            module.id,
            module.family.label(),
            module.view.label(),
            module.title
        );
    }
}

fn print_help() {
    println!(
        "ct2mon {} - Linux resource and token rate monitor",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    println!("Usage: ct2mon [OPTIONS] [SELECTOR...]");
    println!();
    println!("Options:");
    println!("  -h, --help          show this help");
    println!("  -V, --version       show the version");
    println!("      --list-modules  list module ids, families and views");
    println!("      --allow-multiple  start even when another ct2mon instance is running");
    println!();
    println!("Selectors (case-insensitive):");
    println!("  cpu                 CPU graph + CPU text");
    println!("  cpu txt             only the CPU text module");
    println!("  cpu graph           only the CPU graph module");
    println!("  token               token rate cards + token history");
    println!("  memory network      every module of both families");
    println!("  txt | graph         every text or every graph module");
    println!("  Without selectors the config layout is used (dashboard.rows, else dashboard.modules).");
    println!();
    println!("Keys:");
    println!("  1-4 / Tab   switch pages");
    println!("  s           pause/resume polling (on Dashboard/Settings)");
    println!("  e           export the last 60 samples to ~/ct2mon-<ts>.csv");
    println!("  q           minimize the window (sampling continues)");
    println!("  Q / Ctrl+C  quit");
    println!("  Esc         close the monitor (an open prompt still cancels on Esc)");
    println!();
    println!("System page keys:");
    println!("  s / r / /   cycle the sort column / reverse the order / filter");
    println!("  k           kill the selected process (SIGKILL, asks to confirm)");
    println!("  t           stop the selected process (SIGTERM, asks to confirm)");
    println!();
    println!("Settings page keys:");
    println!("  up/down     select a backend, Enter activates it");
    println!("  a / d       add / delete a backend");
    println!("  u / k / n   edit URL / API key / name");
    println!("  p           polling interval in ms (200-10000)");
    println!("  P           process page refresh interval in ms (1000-15000, default 3000)");
    println!("  m           cycle the rate source: auto -> stats -> metrics -> probe");
    println!("  M           model name used by the speed probe");
    println!("  o           probe interval in ms (2000-120000)");
    println!("  x           start/stop the built-in reverse proxy");
    println!("  X           proxy listen address (host:port)");
    println!("  c           open the config file in $VISUAL/$EDITOR (re-read on close)");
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
    println!("Dashboard layout (config.json -> dashboard.rows / dashboard.modules):");
    println!("  graphs: memory-graph swap-graph disk-graph cpu-graph gpu0-graph gpu1-graph gpu2-graph");
    println!("  token:  token-txt token-graph");
    println!("  text:   memory-txt network-txt disk-txt cpu-txt gpu-txt top-txt");
    println!("  dashboard.max_columns: 1-6, text modules are laid out evenly");
    println!("  dashboard.rows: custom layout, one list per screen row, e.g.");
    println!("    \"rows\": [[\"cpu-graph\",\"gpu0-graph\"],[\"token-txt\"],[\"cpu-txt\",\"top-txt\"]]");
    println!("    without it the rows are derived automatically from the module list");
    println!();
    println!("Config file:");
    println!("  {}", config::config_path().display());
}
