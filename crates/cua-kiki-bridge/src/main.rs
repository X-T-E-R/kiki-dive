//! `cua-kiki-bridge` entry point: manual CLI parsing, stderr-only tracing and
//! dispatch into the Kiki driver bridge or the keyless MCP stdio server.
//!
//! No stdout writes happen here except protocol frames; diagnostics go to
//! stderr through `tracing` (check-mcp-stdout and CODING_STANDARDS §7).

use std::{io::Write, process::ExitCode};

use cua_kiki_bridge::protocol::{EntryMode, ProtocolError, open_backend, parse_cli, serve_kiki, serve_mcp, usage};
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

fn write_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn write_stderr(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
}

#[tokio::main]
async fn main() -> ExitCode {
    let options = match parse_cli(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            write_stderr(&format!("{error}\n\n{}\n", usage()));
            return ExitCode::from(2);
        }
    };
    if options.version {
        write_stdout(&format!("cua-kiki-bridge {}\n", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }
    init_tracing();
    let backend = match open_backend(&options).await {
        Ok(backend) => backend,
        Err(error) => {
            tracing::error!(%error, "failed to open bridge backend");
            write_stderr(&format!("cua-kiki-bridge: {error}\n"));
            return ExitCode::from(1);
        }
    };
    tracing::info!(
        mode = ?options.mode,
        backend_mode = backend.mode().as_str(),
        "cua-kiki-bridge starting"
    );
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let result = match options.mode {
        EntryMode::Kiki => serve_kiki(backend, stdin, stdout).await,
        EntryMode::Mcp => serve_mcp(backend, stdin, stdout).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(ProtocolError::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "cua-kiki-bridge failed");
            ExitCode::from(1)
        }
    }
}
