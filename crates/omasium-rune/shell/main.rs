//! Omasium's shell on Rune: `crates/omasium/src/main.rs` as is, after moving it away from the
//! installed browser's files. See `build.rs`.
include!(concat!(env!("OUT_DIR"), "/main.rs"));

#[path = "private_dirs.rs"]
mod private_dirs;
#[path = "look.rs"]
mod rune_look;

fn main() {
    private_dirs::enter();
    rune_look::install();
    omasium_main();
}
