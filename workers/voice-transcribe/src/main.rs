// SPDX-License-Identifier: MIT
// Entrypoint for Kiki Dive's standalone resident `voice-transcribe` worker.
// Vulkan implicit-layer guard ported from upstream Handy/src-tauri/src/main.rs:17-26
// (author: cjpais, Handy v0.10.3 / snapshot da0efb5, MIT license).

use std::ffi::OsString;
use voice_transcribe::{worker, CPU_ONLY_FLAG, PROTOCOL_VERSION, WORKER_FLAG};

fn main() {
    #[cfg(target_os = "windows")]
    configure_windows_vulkan_layers();

    let cpu_only = match parse_args(std::env::args_os().skip(1)) {
        Ok(Action::Run { cpu_only }) => cpu_only,
        Ok(Action::PrintHelp) => {
            println!(
                "voice-transcribe {} (protocol v{})\n\n\
                 USAGE:\n    voice-transcribe [OPTIONS]\n\n\
                 OPTIONS:\n    \
                 {WORKER_FLAG}    Run framed stdin/stdout ASR worker loop (default)\n    \
                 {CPU_ONLY_FLAG}             Initialize only CPU backends (BackendMask::CPU)\n    \
                 -V, --version          Print version and protocol version\n    \
                 -h, --help             Print this help message",
                env!("CARGO_PKG_VERSION"),
                PROTOCOL_VERSION,
            );
            return;
        }
        Ok(Action::PrintVersion) => {
            println!(
                "voice-transcribe {} (protocol v{})",
                env!("CARGO_PKG_VERSION"),
                PROTOCOL_VERSION
            );
            return;
        }
        Err(message) => {
            eprintln!("voice-transcribe: {message}");
            std::process::exit(2);
        }
    };

    std::process::exit(worker::run(cpu_only));
}

enum Action {
    Run { cpu_only: bool },
    PrintHelp,
    PrintVersion,
}

fn parse_args(args: impl Iterator<Item = OsString>) -> Result<Action, String> {
    let mut cpu_only = false;
    for arg in args {
        if arg == WORKER_FLAG {
            continue;
        } else if arg == CPU_ONLY_FLAG {
            cpu_only = true;
        } else if arg == "-h" || arg == "--help" {
            return Ok(Action::PrintHelp);
        } else if arg == "-V" || arg == "--version" {
            return Ok(Action::PrintVersion);
        } else {
            return Err(format!(
                "unknown argument '{}' (expected {WORKER_FLAG} and/or {CPU_ONLY_FLAG})",
                arg.to_string_lossy()
            ));
        }
    }
    Ok(Action::Run { cpu_only })
}

#[cfg(target_os = "windows")]
fn configure_windows_vulkan_layers() {
    // Avoid third-party overlay/capture implicit Vulkan layer crashes before
    // backend initialization, preserving explicit user overrides.
    let keep_implicit =
        env_flag_enabled("KIKI_KEEP_VULKAN_IMPLICIT_LAYERS") || env_flag_enabled("HANDY_KEEP_VULKAN_IMPLICIT_LAYERS");
    if std::env::var_os("VK_LOADER_LAYERS_DISABLE").is_none() && !keep_implicit {
        // SAFETY: Runs on the main thread before any worker threads or native
        // libraries are spawned.
        unsafe {
            std::env::set_var("VK_LOADER_LAYERS_DISABLE", "~implicit~");
        }
    }
}

#[cfg(target_os = "windows")]
fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}
