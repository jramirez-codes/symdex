//! The `symdex` program (see `cli.rs`).

fn main() -> std::process::ExitCode {
    symdex::cli::run(std::env::args().skip(1).collect())
}
