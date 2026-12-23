//! Compiles Omasium's shell from its own sources instead of a fork of them. `lib.rs` and `main.rs`
//! are copied to `OUT_DIR` with every `mod` pointed at its file, or at the one here that takes its
//! place.
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::{env, fs};

use sha2::{Digest, Sha256};

fn main() {
    let here = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = here.join("../../..").canonicalize().unwrap();
    let src = root.join("crates/omasium/src");
    let own = |module: &str| {
        let file = here.join(format!("{module}.rs"));
        file.exists().then_some(file)
    };
    overlay(&src, "lib.rs", &own);
    overlay(&src, "main.rs", &own);
    hash("OMASIUM_LOCK_SHA256", &here.join("../Cargo.lock"));
    hash(
        "OMASIUM_FRAMES_FIXTURE_SHA256",
        &root.join("fixtures/frames.html"),
    );
}

fn overlay(src: &Path, name: &str, own: &dyn Fn(&str) -> Option<PathBuf>) {
    println!("cargo::rerun-if-changed={}", src.join(name).display());
    let mut out = String::new();
    for line in fs::read_to_string(src.join(name)).unwrap().lines() {
        // Inner docs are not allowed in an `include!`d file.
        if line.starts_with("//!") {
            continue;
        }
        let declared = line
            .strip_prefix("pub ")
            .unwrap_or(line)
            .strip_prefix("mod ");
        if let Some(module) = declared.and_then(|rest| rest.strip_suffix(';')) {
            let file = own(module).unwrap_or_else(|| {
                let file = src.join(format!("{module}.rs"));
                if file.exists() {
                    file
                } else {
                    src.join(module).join("mod.rs")
                }
            });
            writeln!(out, "#[path = {file:?}]").unwrap();
        }
        // The A/B binary has something to do first.
        out.push_str(if line == "fn main() {" {
            "fn omasium_main() {"
        } else {
            line
        });
        out.push('\n');
    }
    fs::write(Path::new(&env::var("OUT_DIR").unwrap()).join(name), out).unwrap();
}

fn hash(name: &str, file: &Path) {
    println!("cargo::rerun-if-changed={}", file.display());
    let mut hex = String::new();
    for byte in Sha256::digest(fs::read(file).unwrap()) {
        write!(hex, "{byte:02x}").unwrap();
    }
    println!("cargo::rustc-env={name}={hex}");
}
