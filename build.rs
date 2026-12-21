// Builds the C implementation of hashAB (vendor/hashab, public domain).

fn main() {
    let src = "vendor/hashab/src";
    let mut b = cc::Build::new();
    b.include(src)
        .file(format!("{src}/calcHashAB.c"))
        .file(format!("{src}/generate_key_material.c"))
        .file(format!("{src}/generate_initial_buffer.c"))
        .file(format!("{src}/generate_buffer_from_state_mixing.c"))
        // data.c includes all the tables (data/*.c): they are not compiled separately.
        .file(format!("{src}/data/data.c"))
        .warnings(false);

    // Absolute path without `canonicalize`, which on Windows adds the \\?\ prefix that cl.exe rejects.
    let compat = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("vendor/hashab/compat.h");
    if b.get_compiler().is_like_msvc() {
        b.flag(format!("/FI{}", compat.display()));
    } else {
        b.flag("-include").flag(compat.to_str().unwrap());
        // The code relies on signed overflow wrapping around: without this, GCC and Clang
        // optimize it into something that writes wrong signatures.
        b.flag("-fwrapv");
    }
    b.compile("hashab");

    println!("cargo:rerun-if-changed=vendor/hashab");
}
