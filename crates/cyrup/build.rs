//! Gives the program the same main-thread stack on Windows as it has elsewhere.
//!
//! Windows takes the size from the executable, 1 MiB by default, where Linux and macOS give 8 MiB.
//! In a debug build `cyrup --list-models` overflowed it.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = |name: &str| std::env::var(name).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") != "windows" {
        return;
    }
    let flag = if target("CARGO_CFG_TARGET_ENV") == "msvc" {
        "/STACK:8388608"
    } else {
        "-Wl,--stack,8388608"
    };
    println!("cargo:rustc-link-arg-bins={flag}");
}
