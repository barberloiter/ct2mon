mod api;
mod app;
mod config;
mod proc;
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
    println!("Token monitoring:");
    println!("  Open Settings (4), set the backend URL and API key.");
    println!("  The backend must expose GET /stats with the ct2 statistics schema.");
    println!();
    println!("Dashboard panels (config.json -> dashboard.panels):");
    println!("  memory network disk cpu gpu top");
    println!("  dashboard.max_columns: 1-6, panels are laid out evenly");
    println!();
    println!("Config file:");
    println!("  {}", config::config_path().display());
}
