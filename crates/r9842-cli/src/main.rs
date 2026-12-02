//! `r9842` binary entry point.
//!
//! Parsing and lifecycle live in the library crate so they stay testable; this
//! file only maps the outcome to exit codes:
//!
//! - `0` — help, version, or a clean signal-driven shutdown;
//! - `2` — usage error (bad or missing flags);
//! - `1` — a runtime failure (invalid config, unreachable tunnel, bind failure,
//!   unwritable log).
#![forbid(unsafe_code)]

use std::process::ExitCode;

use r9842_cli::args::{ArgError, Args, HELP, Parsed, parse};

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(code) => code,
        Err(failure) => {
            eprintln!("r9842: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

/// A failure paired with the exit code it deserves.
struct Failure {
    code: u8,
    message: String,
}

impl Failure {
    /// A runtime failure (exit 1).
    fn runtime(message: String) -> Self {
        Self { code: 1, message }
    }

    /// A command-line usage error (exit 2).
    fn usage(error: &ArgError) -> Self {
        Self {
            code: 2,
            message: format!("{error}\nRun `r9842 -h` for usage."),
        }
    }
}

/// Parses the command line and runs the requested mode.
fn run(argv: Vec<String>) -> Result<ExitCode, Failure> {
    match parse(argv) {
        Ok(Parsed::Help) => {
            println!("{HELP}");
            Ok(ExitCode::SUCCESS)
        }
        Ok(Parsed::Version) => {
            println!("r9842 {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        Ok(Parsed::Run(args)) => run_client(args),
        Err(error) => Err(Failure::usage(&error)),
    }
}

/// Starts the client and waits for a signal.
fn run_client(args: Args) -> Result<ExitCode, Failure> {
    r9842_cli::run(args).map_err(Failure::runtime)?;
    Ok(ExitCode::SUCCESS)
}
