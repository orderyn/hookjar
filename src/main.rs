mod cleaner;
mod cli;
mod db;
mod dispatcher;
mod forwarder;
mod list;
mod listen;
mod outcome;
mod output;
mod path;
mod reader;
mod receiver;
mod replay;
mod show;
mod status;
mod target;
mod time;
mod writer;

use std::io::IsTerminal;
use std::process::ExitCode;

use clap::Parser;

use cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false)
        .init();

    let result = match cli.command {
        Command::Listen(args) => listen::run(args),
        Command::List(args) => list::run(args),
        Command::Show(args) => show::run(args),
        Command::Status(args) => status::run(args),
        Command::Replay(args) => replay::run(args),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
