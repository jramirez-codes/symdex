# tree-sitter-blood

The generated parser of Blood's official tree-sitter grammar, copied unchanged from
<https://github.com/anomalyco/tree-sitter-blood> at commit
`53868306130cb4039580b2d12bf9d57684f93ab8` (MIT, see `LICENSE`). It is copied because that
repository has no Rust crate; the `tree-sitter-blood` crate on crates.io is another project.

`build.rs` compiles it. To update, copy `LICENSE`, `src/parser.c`, `src/scanner.c` and
`src/tree_sitter/` from a newer commit, change the commit above, bump `EXTRACTOR_VERSION` in
`src/index/extract.rs`, and run the tests.
