#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

node scripts/cargo-test-parallel.mjs --locked --features test-clock

(
  cd manager
  cargo build --locked
  cargo test --locked --lib
  if [[ "${PI_FAMULUS_LOCAL_RELAY_CONFORMANCE:-0}" == "1" ]]; then
    PI_FAMULUS_RELAY_CONFORMANCE=1 cargo test --locked --features test-clock --test relay_conformance rust_relay_ -- --ignored --test-threads=1
  fi
)
