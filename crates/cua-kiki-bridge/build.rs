//! Tells the macOS executable what `deskdive` links with.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        // Link arguments of a dependency's build script stay there. The framework is weak,
        // because macOS 11 does not have it. The runtime library answers `@available`.
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
    }
}
