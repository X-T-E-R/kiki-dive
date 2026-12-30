// Native capture tests also exercise the private, platform-independent macOS filter
// and password-focus logic. Locate `divekit-desktop` via official `cargo metadata`
// (or an explicit `KIKI_DIVE_SDK_ROOT` override) and degrade gracefully to a
// `compile_error!` stub when workspace metadata cannot resolve (e.g. standalone CLI
// builds missing unrelated workspace crates, or vendored builds without Cargo).
fn macos_test_dir_from_sdk_root(sdk: &std::path::Path) -> Option<std::path::PathBuf> {
    let macos = sdk.join("crates/divekit-desktop/src/desktop/macos");
    (macos.join("protected.rs").is_file() && macos.join("filter.rs").is_file()).then_some(macos)
}

fn resolve_macos_test_dir() -> Option<std::path::PathBuf> {
    if let Some(explicit) = std::env::var_os("KIKI_DIVE_SDK_ROOT").filter(|v| !v.is_empty()) {
        return macos_test_dir_from_sdk_root(std::path::Path::new(&explicit));
    }

    let mut cmd = std::process::Command::new(
        std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
    );
    if let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR").filter(|v| !v.is_empty()) {
        cmd.current_dir(manifest_dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.args(["metadata", "--offline", "--locked", "--format-version", "1"]);
    if let Ok(target) = std::env::var("TARGET")
        && !target.is_empty()
    {
        cmd.args(["--filter-platform", &target]);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let manifest_path = meta["packages"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == "divekit-desktop")?
        .get("manifest_path")?
        .as_str()?;
    let macos = std::path::Path::new(manifest_path)
        .parent()?
        .join("src/desktop/macos");
    (macos.join("protected.rs").is_file() && macos.join("filter.rs").is_file()).then_some(macos)
}

fn sdk_test_sources() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-env-changed=KIKI_DIVE_SDK_ROOT");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    if let Some(macos) = resolve_macos_test_dir() {
        std::fs::write(
            out.join("macos_tests.rs"),
            format!(
                "#[path = {:?}] mod protected;\n#[path = {:?}] mod filter;\n",
                macos.join("protected.rs"),
                macos.join("filter.rs")
            ),
        )
        .unwrap();
    } else {
        // Production builds (e.g. standalone `kiki-dive-cli` without unrelated workspace
        // crates cached, or vendored builds) never compile `tests/native_macos_suite.rs`;
        // emit a `compile_error!` stub so production compiles cleanly while that test
        // fails explicitly if invoked without resolvable SDK sources.
        std::fs::write(
            out.join("macos_tests.rs"),
            "compile_error!(\"locked divekit-desktop test sources unavailable; ensure cargo metadata succeeds or set KIKI_DIVE_SDK_ROOT to run native_macos_suite\");\n",
        )
        .unwrap();
    }
}

fn main() {
    sdk_test_sources();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // cc otherwise targets the SDK version and Clang can fold away
        // @available(macOS 14, *), bypassing Quartz on older systems.
        const TARGET: &str = "MACOSX_DEPLOYMENT_TARGET";
        println!("cargo:rerun-if-env-changed={TARGET}");
        let mut build = cc::Build::new();
        if std::env::var_os(TARGET).is_none() {
            build.env(TARGET, "11.0");
        }
        build.flag("-fobjc-arc").flag("-fblocks");
        // Recording bridge and AV/Video/Audio frameworks are strictly gated behind the
        // `recording` feature so Form A (--no-default-features) never compiles or links them.
        if std::env::var_os("CARGO_FEATURE_RECORDING").is_some() {
            let recorder = "src/recording/macos_recorder.m";
            println!("cargo:rerun-if-changed={recorder}");
            build.clone().file(recorder).compile("kiki_dive_recorder");
            for framework in ["AVFoundation", "VideoToolbox", "CoreMedia", "CoreVideo", "AudioToolbox"] {
                println!("cargo:rustc-link-lib=framework={framework}");
            }
        }
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        // The sherpa-onnx dylibs are looked up through @rpath, and link arguments from
        // the build scripts of those crates do not reach binaries that depend on them.
        if std::env::var_os("CARGO_FEATURE_VOICE_HUB").is_some() {
            for dir in ["@executable_path", "@executable_path/../Frameworks"] {
                println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
            }
        }
    }

    // Mirror shared voice-hub native DLLs placed by sherpa-onnx-sys in
    // `<target>/<profile>/` into `<target>/<profile>/deps/` so Windows `cargo test` harnesses
    // resolve them without STATUS_DLL_NOT_FOUND. Strictly gated behind `voice-hub` so Form A
    // (`--no-default-features`) stays untouched.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var_os("CARGO_FEATURE_VOICE_HUB").is_some()
        && let Some(out_dir) = std::env::var_os("OUT_DIR")
    {
        let out_path = std::path::PathBuf::from(out_dir);
        // `<profile>/build/<package>-<hash>/out`, or `<profile>/build/<package>/<hash>/out` since
        // Cargo changed its layout.
        if let Some(profile_dir) = out_path
            .ancestors()
            .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
            .and_then(|dir| dir.parent())
        {
            let mut dest_dirs = vec![profile_dir.join("deps")];
            if let Some(profile_name) = profile_dir.file_name() {
                let target_root = std::env::var_os("CARGO_TARGET_DIR")
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("CARGO_MANIFEST_DIR").map(|d| std::path::PathBuf::from(d).join("target"))
                    });
                if let Some(target_root) = target_root {
                    let artifact_dir = target_root.join(profile_name);
                    if artifact_dir != profile_dir {
                        dest_dirs.push(artifact_dir);
                    }
                }
            }
            for dir in &dest_dirs {
                if let Err(err) = std::fs::create_dir_all(dir) {
                    println!("cargo:warning=cannot create {}: {err}", dir.display());
                }
            }
            for dll in [
                "onnxruntime.dll",
                "onnxruntime_providers_shared.dll",
                "sherpa-onnx-c-api.dll",
                "sherpa-onnx-cxx-api.dll",
            ] {
                let src = profile_dir.join(dll);
                if let Ok(src_meta) = std::fs::metadata(&src) {
                    for dir in &dest_dirs {
                        let dst = dir.join(dll);
                        let same = std::fs::metadata(&dst)
                            .map(|m| m.len() == src_meta.len())
                            .unwrap_or(false);
                        if !same && let Err(err) = std::fs::copy(&src, &dst) {
                            println!("cargo:warning=cannot copy {dll} to {}: {err}", dir.display());
                        }
                    }
                }
            }
        }
    }
}
