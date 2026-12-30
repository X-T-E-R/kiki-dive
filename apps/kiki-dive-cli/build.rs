//! Tells native executables where their bundled runtime shared libraries live.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        // The voice libraries are looked up through @rpath: beside the executable, or in
        // the app bundle's Frameworks.
        for dir in ["@executable_path", "@executable_path/../Frameworks"] {
            println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
        }
        // `kiki-dive-runtime` uses these, and link arguments of a dependency's build script stay there.
        // The framework is weak, because macOS 11 does not have it. The runtime library
        // answers `@available`.
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
    } else if target_os == "linux" {
        // Look up bundled voice `.so` libraries beside the installed `kikidive` binary.
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
    }
}
