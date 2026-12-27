//! Form B single binary entrypoint (`kikidive`), sharing the exact same CLI as `rust-cua`.

use std::process::ExitCode;

fn main() -> ExitCode {
    rust_cua::cli_entry::run_main("kikidive")
}
