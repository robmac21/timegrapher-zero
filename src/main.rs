//! Timegrapher: listens to a mechanical watch through the CardputerZero's
//! microphone and shows how fast or slow it runs, its beat error, and a
//! trace of every tick. For Gh0st OS, on SDK v1.
//!
//! The same binary also runs as a command-line analyzer:
//!   timegrapher-zero --analyze [file.wav] [--bph 28800] [--ppm 12.5]

mod app;
mod cli;
mod stack;
mod tg;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--analyze") {
        std::process::exit(cli::main(&args[2..]));
    }
    gh0st_app::run(app::App::new());
}
