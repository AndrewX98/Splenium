//! BrainFuck — a Brainfuck compiler for x86-64 Linux.
//!
//! This binary is a thin wrapper: `cli` decides what to do, `pipeline` does it.

use brainfuck::{cli, pipeline};
use std::process::ExitCode;

fn main() -> ExitCode {
    let request = match cli::parse(std::env::args_os().skip(1)) {
        Ok(cli::Command::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(cli::Command::Run(request)) => request,
        Err(err) => return fail(&err),
    };

    match pipeline::compile(&request) {
        Ok(report) => {
            println!(
                "{}   {} ops   {} B",
                request.out.display(),
                report.ops,
                report.size
            );
            ExitCode::SUCCESS
        }
        Err(err) => fail(&err),
    }
}

fn fail(message: &dyn std::fmt::Display) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::FAILURE
}
