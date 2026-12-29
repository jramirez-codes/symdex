//! Compiles the grammars in `vendor/`, which have no crate of their own.

fn main() {
    let src = "vendor/tree-sitter-blood/src";
    println!("cargo:rerun-if-changed={src}");
    cc::Build::new()
        .include(src)
        .file(format!("{src}/parser.c"))
        .file(format!("{src}/scanner.c"))
        .flag_if_supported("/utf-8")
        .warnings(false)
        .compile("tree-sitter-blood");
}
