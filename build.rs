fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let file = "src/desktop/macos/screenshot.m";
        println!("cargo:rerun-if-changed={file}");
        // cc otherwise targets the SDK version and Clang can fold away
        // @available(macOS 14, *), bypassing Quartz on older systems.
        const TARGET: &str = "MACOSX_DEPLOYMENT_TARGET";
        println!("cargo:rerun-if-env-changed={TARGET}");
        let mut build = cc::Build::new();
        if std::env::var_os(TARGET).is_none() {
            build.env(TARGET, "11.0");
        }
        build.flag("-fobjc-arc").flag("-fblocks");
        // Cargo runs the same build script for tests and normal builds. Only
        // the Rust unit tests link this second copy of the bridge.
        let fixture = "tests/fixtures/screencapturekit.m";
        println!("cargo:rerun-if-changed={fixture}");
        build
            .clone()
            .file(fixture)
            .cargo_metadata(false)
            .compile("deskdive_capture_fixture");
        // Recording bridge and AV/Video/Audio frameworks are strictly gated behind the
        // `recording` feature so Form A (--no-default-features) never compiles or links them.
        if std::env::var_os("CARGO_FEATURE_RECORDING").is_some() {
            let recorder = "src/recording/macos_recorder.m";
            println!("cargo:rerun-if-changed={recorder}");
            build.clone().file(recorder).compile("deskdive_recorder");
            for framework in [
                "AVFoundation",
                "VideoToolbox",
                "CoreMedia",
                "CoreVideo",
                "AudioToolbox",
            ] {
                println!("cargo:rustc-link-lib=framework={framework}");
            }
        }
        build.file(file).compile("deskdive_capture");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        // The sherpa-onnx / piper dylibs are looked up through @rpath, and link arguments from
        // the build scripts of those crates do not reach binaries that depend on them.
        if std::env::var_os("CARGO_FEATURE_VOICE_HUB").is_some() {
            for dir in ["@executable_path", "@executable_path/../Frameworks"] {
                println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
            }
        }
    }

    // Mirror shared voice-hub native DLLs placed by sherpa-onnx-sys / piper-phonemize-sys in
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
                        std::env::var_os("CARGO_MANIFEST_DIR")
                            .map(|d| std::path::PathBuf::from(d).join("target"))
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
                "piper_phonemize_core.dll",
                "piper_phonemize_cxx_api.dll",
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
