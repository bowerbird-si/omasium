//! Omasium's shell on Rune: `crates/omasium/src/main.rs` as is, after moving it away from the
//! installed browser's files. See `build.rs`.
include!(concat!(env!("OUT_DIR"), "/main.rs"));

#[path = "private_dirs.rs"]
mod private_dirs;

fn main() {
    private_dirs::enter();
    omasium_main();
}
