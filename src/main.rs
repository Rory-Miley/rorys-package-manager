mod cache;
mod cli;
pub mod config;
pub mod config_tui;
pub mod formula;
mod installer;
mod local;
mod migrate;
mod network;
pub mod paths;
pub mod progress;
mod recipe;
mod self_update;
pub mod tool_installer;
mod version;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let code = cli::run(&args);
    std::process::exit(code);
}
