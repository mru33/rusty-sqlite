#!/usr/bin/env bash
# Installs the Rust toolchain into the current user's home (no sudo needed).
set -euo pipefail

if [ -x "$HOME/.cargo/bin/rustup" ]; then
  echo "rustup already installed"
else
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile default --no-modify-path
fi

export PATH="$HOME/.cargo/bin:$PATH"
rustup default stable
rustup component add rustfmt clippy
cargo --version
rustc --version
