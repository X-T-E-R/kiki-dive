//! Form B single binary entrypoint (`kikidive`).

use std::process::ExitCode;

fn main() -> ExitCode {
    kiki_dive_cli::cli_entry::run_main("kikidive")
}
