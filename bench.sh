#!/usr/bin/env bash
# The symdex token benchmark: on ROOT (default: this repository), tokens (cl100k) for whole-file
# reads vs get_file_summary vs get_symbol_source over a sample of files and functions, and JSON
# vs the compact NCX1 format for each tool's output. Prints Markdown tables (those in
# README.md). Usage: ./bench.sh [ROOT]
set -euo pipefail

repo=$(cd "$(dirname "$0")" && pwd)
if [ $# -gt 0 ]; then export SYMDEX_BENCH_ROOT=$(cd "$1" && pwd); fi
cargo test --manifest-path "$repo/Cargo.toml" --release -q --test bench -- --ignored --nocapture 2>&1 |
  sed -n '/^Indexed /,/^| all /p'
