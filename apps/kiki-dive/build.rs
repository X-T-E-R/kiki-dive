//! Gives the Windows executable its icon, version and manifest, and the macOS one
//! its system framework and the places its libraries are in.

fn main() {
    println!("cargo:rerun-if-changed=assets/app");
    // The voice libraries are looked up through @rpath: beside the executable, or in
    // the app bundle's Frameworks.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        for dir in ["@executable_path", "@executable_path/../Frameworks"] {
            println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
        }
        // `kiki-dive-runtime` uses these, and link arguments of a dependency's build script stay there.
        // The framework is weak, because macOS 11 does not have it. The runtime library
        // answers `@available`.
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
    }
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        // Native Shell shows resource 1 in windows and on the taskbar.
        resource
            .set_icon_with_id("assets/app/icon.ico", "1")
            .set("ProductName", "Kiki Dive")
            .set("FileDescription", "Kiki Dive")
            .set_manifest_file("assets/app/kiki-dive.manifest");
        resource.compile().expect("the executable's resources compile");
    }
}
