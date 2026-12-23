//! Tells the macOS executables which system framework they need and where their libraries are.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // The voice libraries are looked up through @rpath: beside the executable, or in
    // the app bundle's Frameworks.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        for dir in ["@executable_path", "@executable_path/../Frameworks"] {
            println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
        }
        // `deskdive` uses these, and link arguments of a dependency's build script stay there.
        // The framework is weak, because macOS 11 does not have it. The runtime library
        // answers `@available`.
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
    }
}
