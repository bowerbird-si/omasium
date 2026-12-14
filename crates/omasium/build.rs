fn main() {
    // cef-dll-sys stages Linux runtime files next to the executable.
    #[cfg(feature = "cef")]
    println!("cargo:rustc-link-arg-bin=omasium-cef=-Wl,-rpath,$ORIGIN");
}
