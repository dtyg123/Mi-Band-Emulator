#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$script_dir"

target="${TARGET:-}"
if [[ -z "$target" ]]; then
    target="$(rustc -vV | sed -n 's/^host: //p')"
fi

if [[ "${1:-}" == "--test" ]]; then
    cargo test --locked --release --manifest-path Cargo.toml --target "$target"
else
    cargo build --locked --release --manifest-path Cargo.toml --target "$target"
fi
