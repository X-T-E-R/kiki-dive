//! Form B single binary entrypoint (`rust-cua`).

use std::process::ExitCode;

fn main() -> ExitCode {
    rust_cua::cli_entry::run_main("rust-cua")
}
