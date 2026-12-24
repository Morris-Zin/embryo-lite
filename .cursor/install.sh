#!/usr/bin/env bash
# Fetches and builds what the tests need, so that an agent does not wait for it.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo test --locked --no-run
if [ -f desktop/Cargo.toml ]; then
  (cd desktop && cargo test --locked --no-run)
fi
