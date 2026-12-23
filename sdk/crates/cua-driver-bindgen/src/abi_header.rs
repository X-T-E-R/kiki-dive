// Ported from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-bindgen/src/abi_header.rs:1-55)
// Generates and checks `sdk/include/cua_driver_abi.h` from `cua-driver-sdk/src/abi.rs`.

use std::path::PathBuf;

fn fail(message: String) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

fn main() {
    let check = std::env::args().skip(1).any(|argument| argument == "--check");
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|error| fail(format!("canonicalize sdk workspace: {error}")));
    let crate_dir = workspace.join("crates/cua-driver-sdk");
    let config_path = crate_dir.join("cbindgen.toml");
    let output_path = workspace.join("include/cua_driver_abi.h");
    let config = cbindgen::Config::from_file(&config_path)
        .unwrap_or_else(|error| fail(format!("read {}: {error}", config_path.display())));
    let bindings = cbindgen::Builder::new()
        .with_crate(&crate_dir)
        .with_config(config)
        .generate()
        .unwrap_or_else(|error| fail(format!("generate Cua Driver ABI header: {error}")));
    let mut generated = Vec::new();
    bindings.write(&mut generated);
    let generated = String::from_utf8(generated)
        .unwrap_or_else(|error| fail(format!("cbindgen emitted non-UTF-8 header: {error}")));
    // `Option<extern "C" fn>` is ABI-compatible with a nullable C function
    // pointer. cbindgen emits an opaque Option typedef for the alias; present
    // the actual callback type in the public C declaration instead.
    let generated = generated
        .replace(
            "typedef struct Option_CuaDriverCompletionV1 Option_CuaDriverCompletionV1;\n\n",
            "",
        )
        .replace(
            "Option_CuaDriverCompletionV1 callback",
            "CuaDriverCompletionV1 callback",
        );

    if check {
        let existing = std::fs::read_to_string(&output_path)
            .unwrap_or_else(|error| fail(format!("read {}: {error}", output_path.display())));
        if existing != generated {
            eprintln!(
                "{} is stale; run `cargo run -p cua-driver-bindgen --bin cua-driver-abi-header`",
                output_path.display()
            );
            std::process::exit(1);
        }
        println!("{} is in sync", output_path.display());
    } else {
        if let Some(parent) = output_path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            fail(format!("create {}: {error}", parent.display()));
        }
        std::fs::write(&output_path, generated)
            .unwrap_or_else(|error| fail(format!("write {}: {error}", output_path.display())));
        println!("generated {}", output_path.display());
    }
}
