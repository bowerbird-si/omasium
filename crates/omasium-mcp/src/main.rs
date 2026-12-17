#![forbid(unsafe_code)]

use clap::Parser;
use omasium_mcp::{Cli, execute};
use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stderr = io::stderr().lock();
    let code = execute(cli, stdin.lock(), stdout, &mut stderr);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
