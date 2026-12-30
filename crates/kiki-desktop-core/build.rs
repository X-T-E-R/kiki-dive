//! Tells the macOS test executables which system framework they need.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // `kiki-dive-runtime` uses it, and link arguments of a dependency's build script stay there.
    // Weak, because macOS 11 does not have the framework.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
}
