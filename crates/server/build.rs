//! Compiles Trove's hashing code to WebAssembly for the browser app.

use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo"));
    let here = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));
    let root = here.join("../..");
    for p in ["crates/wasm", "crates/core/src/hash.rs", "crates/core/src/frame.rs", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={}", root.join(p).display());
    }
    println!("cargo:rerun-if-changed=web");
    let target = out.join("wasm");
    let mut cargo = Command::new(env::var_os("CARGO").expect("set by cargo"));
    cargo
        .current_dir(&root)
        .args([
            "build",
            "--profile",
            "wasm",
            "--locked",
            "-p",
            "trove-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        // Flags for the machine this is built for mean nothing here.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .env("RUSTFLAGS", "-C target-feature=+simd128");
    let ok = cargo.status().is_ok_and(|s| s.success());
    assert!(ok, "cannot build crates/wasm. Is the target there? rustup target add wasm32-unknown-unknown");
    fs::copy(target.join("wasm32-unknown-unknown/wasm/trove_wasm.wasm"), out.join("trove.wasm"))
        .expect("the build made a file");
}
