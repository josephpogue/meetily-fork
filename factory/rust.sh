#!/bin/bash
# The Rust tests (`cargo test`). They need macOS (Metal, cidre), so they run on this Mac as the `fast` tier, through
# the machine's heavy job queue. The build folder is shared by all worktrees, so only the first run builds everything.
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$HOME/.cache/meetily-fork/test-target"
# llama.cpp's bundled web server does not compile against Homebrew's OpenSSL 4, so CMake is pointed at OpenSSL 3.
export OPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"
cd "$(dirname "$0")/.."
# Tauri refuses to build without its two sidecar programs: ffmpeg is fetched by build.rs, llama-helper is built here.
triple=$(rustc -vV | sed -n 's/^host: //p')
cargo build --locked -p llama-helper
mkdir -p frontend/src-tauri/binaries
cp "$CARGO_TARGET_DIR/debug/llama-helper" "frontend/src-tauri/binaries/llama-helper-$triple"
# The test programs get an empty HOME. The app reads `~/brain/vault` when no vault is set, so without this a test
# reads this Mac's real vault, and a large one makes a note redraft slower than the tests wait.
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
runner="CARGO_TARGET_$(echo "$triple" | tr 'a-z-' 'A-Z_')_RUNNER"
env "$runner=env HOME=$home" cargo test --locked --workspace
