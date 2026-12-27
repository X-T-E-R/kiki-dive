// SPDX-License-Identifier: MIT
// Ported from donors/Handy/src-tauri/build.rs:18-37,70-264
// (author: cjpais, Handy v0.10.3 / snapshot da0efb5, MIT license).
//
// Stages transcribe-cpp's shared runtime libraries, loadable ggml backend
// modules (CPU ISA variants + optional Vulkan/CUDA/ROCm), and optional VC++/OpenMP
// runtime DLLs into `transcribe-libs/` and alongside the worker executable so
// the worker directory stays completely self-contained without polluting the
// desktop GUI or audio.cpp directories.

#![allow(clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn main() {
    // Linux ships transcribe-cpp as shared libtranscribe + loadable ggml backend
    // modules under `dynamic-backends`. Bake $ORIGIN-relative rpath entries so
    // `voice-transcribe` resolves its co-located libs without touching /usr/lib.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN:$ORIGIN/transcribe-libs");
    }

    // Stage transcribe-cpp's shared runtime libraries and dlopen'd ggml backend
    // modules. Self-gates on `DEP_TRANSCRIBE_CPP_RUNTIME_DIR` (present only in
    // `shared` / `dynamic-backends` builds; no-op for static builds).
    let staged_transcribe = stage_transcribe_runtime_libs();

    // Must run after transcribe staging because that helper recreates `transcribe-libs/`.
    let staged_vc = stage_vc_runtime_dlls();

    // Mirror staged DLLs beside the built worker executable (and test binaries)
    // on Windows so `cargo test` and direct runs of `target/<profile>/voice-transcribe.exe`
    // find `transcribe.dll` and `ggml-*.dll` without manual copying or PATH hacks.
    if (!staged_transcribe.is_empty() || !staged_vc.is_empty())
        && std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
    {
        mirror_staged_libs_to_target_dirs();
    }
}

fn staging_dir() -> PathBuf {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    manifest_dir.join("transcribe-libs")
}

/// Stage the MSVC runtime DLLs into `transcribe-libs/` for app-local deployment.
///
/// transcribe.cpp's native stack links the VC++ runtime dynamically (/MD).
/// Shipping the DLLs beside `voice-transcribe.exe` covers machines without a
/// current Microsoft redistributable installed.
///
/// Driven by `KIKI_VC_REDIST_DIRS` (with `HANDY_VC_REDIST_DIRS` fallback for
/// donor CI compatibility). Copies only `msvcp140*`, `vcruntime140*`, and
/// `vcomp140*` DLLs and no-ops when neither env var is set.
fn stage_vc_runtime_dlls() -> Vec<String> {
    println!("cargo:rerun-if-env-changed=KIKI_VC_REDIST_DIRS");
    println!("cargo:rerun-if-env-changed=HANDY_VC_REDIST_DIRS");

    let redist_dirs = std::env::var_os("KIKI_VC_REDIST_DIRS").or_else(|| std::env::var_os("HANDY_VC_REDIST_DIRS"));
    let Some(redist_dirs) = redist_dirs else {
        return Vec::new();
    };
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Vec::new();
    }

    let dest = staging_dir();
    if let Err(e) = std::fs::create_dir_all(&dest) {
        panic!("create transcribe-libs staging dir {}: {e}", dest.display());
    }

    let mut copied: Vec<String> = Vec::new();
    for dir in std::env::split_paths(&redist_dirs) {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => panic!("VC redist dir read failed for {}: {e}", dir.display()),
        };
        for entry in entries.flatten() {
            let src = entry.path();
            let name = src.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
            let lower = name.to_lowercase();
            let wanted = lower.ends_with(".dll")
                && (lower.starts_with("msvcp140")
                    || lower.starts_with("vcruntime140")
                    || lower.starts_with("vcomp140"));
            if wanted {
                if let Err(e) = std::fs::copy(&src, dest.join(&name)) {
                    panic!("copy {}: {e}", src.display());
                }
                copied.push(lower);
            }
        }
    }

    for required in ["msvcp140.dll", "vcruntime140.dll"] {
        if !copied.iter().any(|n| n == required) {
            panic!(
                "VC redist dir env var is set but {required} was not found; \
                 the app-local VC++ runtime would be incomplete"
            );
        }
    }
    println!(
        "cargo:warning=Staged {} VC++ runtime DLL(s) into {}",
        copied.len(),
        dest.display()
    );
    copied
}

/// Stage transcribe-cpp's shared runtime libraries into `transcribe-libs/` so
/// the worker directory stays self-contained.
///
/// Source dirs arrive as `DEP_TRANSCRIBE_CPP_RUNTIME_DIR` and
/// `DEP_TRANSCRIBE_CPP_MODULE_DIR`, forwarded one hop by `transcribe-cpp`
/// (`links = "transcribe_cpp"`) from `transcribe-cpp-sys`.
fn stage_transcribe_runtime_libs() -> Vec<String> {
    println!("cargo:rerun-if-env-changed=DEP_TRANSCRIBE_CPP_RUNTIME_DIR");
    println!("cargo:rerun-if-env-changed=DEP_TRANSCRIBE_CPP_MODULE_DIR");

    let Some(runtime_dir) = std::env::var_os("DEP_TRANSCRIBE_CPP_RUNTIME_DIR") else {
        return Vec::new();
    };

    let mut dirs = BTreeSet::new();
    dirs.insert(PathBuf::from(runtime_dir));
    if let Some(module_dir) = std::env::var_os("DEP_TRANSCRIBE_CPP_MODULE_DIR") {
        dirs.insert(PathBuf::from(module_dir));
    }

    let dest = staging_dir();
    let _ = std::fs::remove_dir_all(&dest);
    if let Err(e) = std::fs::create_dir_all(&dest) {
        panic!("create transcribe-libs staging dir {}: {e}", dest.display());
    }

    let mut libs: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in &dirs {
        println!("cargo:rerun-if-changed={}", dir.display());
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => panic!("read {}: {e}", dir.display()),
        };
        for entry in entries.flatten() {
            let src = entry.path();
            let name = src.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let is_lib =
                name.ends_with(".dll") || name.ends_with(".dylib") || name.ends_with(".so") || name.contains(".so.");
            if is_lib {
                libs.insert(name.to_string(), src);
            }
        }
    }

    let mut best: BTreeMap<&str, (&str, &PathBuf, usize)> = BTreeMap::new();
    for (name, src) in &libs {
        let (stem, rank) = match split_versioned_so(name) {
            None => (name.as_str(), 0),
            Some((stem, 0)) => (stem, usize::MAX),
            Some((stem, depth)) => (stem, depth - 1),
        };
        match best.get(stem) {
            Some(&(_, _, existing)) if existing <= rank => {}
            _ => {
                best.insert(stem, (name, src, rank));
            }
        }
    }

    let mut copied = Vec::new();
    for &(name, src, _) in best.values() {
        if let Err(e) = std::fs::copy(src, dest.join(name)) {
            panic!("copy {}: {e}", src.display());
        }
        copied.push(name.to_string());
    }
    if copied.is_empty() {
        panic!(
            "no transcribe-cpp runtime libraries found under {dirs:?}; a shared / \
             dynamic-backends build must ship them or the worker registers zero \
             compute devices"
        );
    }
    println!(
        "cargo:warning=Staged {} transcribe-cpp runtime library file(s) into {}",
        copied.len(),
        dest.display()
    );
    copied
}

/// Mirror the staged DLLs next to the Cargo-built binary (`target/<profile>/`
/// and `target/<profile>/deps/` plus the build-dir profile directory when
/// `build.build-dir` is relocated) so Windows resolves `transcribe.dll` and
/// `ggml-*.dll` directly from the executable directory during local runs and
/// `cargo test`.
fn mirror_staged_libs_to_target_dirs() {
    let staged = staging_dir();
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let target = std::env::var("TARGET").ok();
    let host = std::env::var("HOST").ok();
    let cross_subdir = match (target.as_deref(), host.as_deref()) {
        (Some(t), Some(h)) if t != h => Some(t.to_string()),
        _ => None,
    };

    let mut targets: BTreeSet<PathBuf> = BTreeSet::new();

    // 1. Standard artifact directory (`CARGO_TARGET_DIR` or `<manifest>/target`).
    let artifact_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("CARGO_MANIFEST_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("target")
        });
    let artifact_profile = match &cross_subdir {
        Some(triple) => artifact_root.join(triple).join(&profile),
        None => artifact_root.join(&profile),
    };
    targets.insert(artifact_profile.clone());
    targets.insert(artifact_profile.join("deps"));

    // 2. Relocated `build.build-dir` (when configured in `.cargo/config.toml`),
    //    where Cargo places intermediate test executables under `<profile>/deps`.
    if let Some(out_dir) = std::env::var_os("OUT_DIR").map(PathBuf::from) {
        // `<profile>/build/<package>-<hash>/out`, or `<profile>/build/<package>/<hash>/out` since
        // Cargo changed its layout.
        let build_profile = out_dir
            .ancestors()
            .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
            .and_then(Path::parent);
        if let Some(build_profile) = build_profile {
            targets.insert(build_profile.to_path_buf());
            targets.insert(build_profile.join("deps"));
        }
    }

    let Ok(entries) = std::fs::read_dir(&staged) else {
        return;
    };
    let staged_files: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_str()?.to_string();
            path.is_file().then_some((name, path))
        })
        .collect();

    for dir in targets {
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        for (name, src) in &staged_files {
            let dst = dir.join(name);
            if let Err(e) = std::fs::copy(src, &dst) {
                println!("cargo:warning=copy {name} to {}: {e}", dir.display());
            }
        }
    }
}

/// Split a versioned ELF shared-library name into (stem, version depth):
/// `libfoo.so` -> ("libfoo", 0), `libfoo.so.0` -> ("libfoo", 1),
/// `libfoo.so.0.2.0` -> ("libfoo", 3).
fn split_versioned_so(name: &str) -> Option<(&str, usize)> {
    let idx = name.find(".so")?;
    let (stem, rest) = (&name[..idx], &name[idx + 3..]);
    if rest.is_empty() {
        return Some((stem, 0));
    }
    let comps: Vec<&str> = rest.strip_prefix('.')?.split('.').collect();
    comps
        .iter()
        .all(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()))
        .then_some((stem, comps.len()))
}
