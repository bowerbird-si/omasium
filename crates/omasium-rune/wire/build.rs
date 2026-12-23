//! Compiles Omasium's real transport types without GPUI and without a forked copy: the A/B shell
//! has to speak the exact wire format of the shipped `omasium-cef`, so a drifting duplicate would
//! defeat the experiment. `lib.rs` declares three GPU modules that need GPUI or ash; those are
//! dropped, every other `mod` is pointed at its source file.
use std::path::Path;
use std::{env, fs};

const GPUI_BOUND: [&str; 3] = ["gpu", "gpu_surface", "surface_check"];

fn main() {
    let manifest = env::var("CARGO_MANIFEST_DIR").unwrap();
    let src = Path::new(&manifest)
        .join("../../omasium/src")
        .canonicalize()
        .unwrap();
    let lib = src.join("lib.rs");
    println!("cargo:rerun-if-changed={}", lib.display());

    // `diagnostics.rs` reads these at compile time; the shipped crate's build script hashes the lock
    // and the frames fixture. Neither applies to this experiment, so say so in the diagnostics.
    println!("cargo::rustc-env=OMASIUM_LOCK_SHA256=rune-ab");
    println!("cargo::rustc-env=OMASIUM_FRAMES_FIXTURE_SHA256=rune-ab");

    let mut out = String::new();
    // An attribute such as `#[cfg(target_os = "linux")]` belongs to the item after it.
    let mut attrs = String::new();
    for line in fs::read_to_string(&lib).unwrap().lines() {
        // Inner docs are not allowed in an `include!`d file.
        if line.starts_with("//!") {
            continue;
        }
        if line.starts_with("#[cfg(") {
            attrs.push_str(line);
            attrs.push('\n');
            continue;
        }
        let module = line
            .strip_prefix("pub mod ")
            .and_then(|rest| rest.strip_suffix(';'));
        match module {
            Some(name) if GPUI_BOUND.contains(&name) => {}
            Some(name) => {
                let file = src.join(format!("{name}.rs"));
                out.push_str(&format!("{attrs}#[path = {file:?}]\n{line}\n"));
            }
            None => out.push_str(&format!("{attrs}{line}\n")),
        }
        attrs.clear();
    }
    fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("omasium_lib.rs"),
        out,
    )
    .unwrap();
}
