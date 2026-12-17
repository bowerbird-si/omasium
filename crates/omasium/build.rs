use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::fs;
use std::path::Path;

fn main() {
    // cef-dll-sys stages Linux runtime files next to the executable.
    #[cfg(feature = "cef")]
    println!("cargo:rustc-link-arg-bin=omasium-cef=-Wl,-rpath,$ORIGIN");

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let root = Path::new(&manifest_dir).join("../..");
    emit_sha256("OMASIUM_LOCK_SHA256", &root.join("Cargo.lock"));
    emit_sha256(
        "OMASIUM_FRAMES_FIXTURE_SHA256",
        &root.join("fixtures/frames.html"),
    );
}

fn emit_sha256(env_name: &str, path: &Path) {
    println!("cargo::rerun-if-changed={}", path.display());
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").unwrap();
    }
    println!("cargo::rustc-env={env_name}={hex}");
}
