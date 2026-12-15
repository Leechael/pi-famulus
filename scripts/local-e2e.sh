#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ ! -d "$ROOT/extension/node_modules" ]]; then
  echo "Missing extension/node_modules. Run: (cd extension && npm ci)" >&2
  exit 1
fi
if [[ ! -d "$ROOT/eval/node_modules" ]]; then
  echo "Missing eval/node_modules. Run: (cd eval && npm ci)" >&2
  exit 1
fi

(
  cd "$ROOT/manager"
  cargo build --locked --release
)

exe_suffix=""
if [[ "${OS:-}" == "Windows_NT" ]]; then
  exe_suffix=".exe"
fi

export PI_FAMULUS_MANAGER_PATH="$ROOT/manager/target/release/pi-famulus${exe_suffix}"
if [[ ! -x "$PI_FAMULUS_MANAGER_PATH" ]]; then
  echo "Expected release manager binary at $PI_FAMULUS_MANAGER_PATH" >&2
  exit 1
fi

if [[ -n "$exe_suffix" ]]; then
  export PI_BIN="$ROOT/eval/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
else
  export PI_BIN="$ROOT/eval/node_modules/.bin/pi"
fi
export PI_FAMULUS_INTEG=1

(
  cd "$ROOT/extension"
  npx vitest run tests/integration/real-manager.test.ts tests/integration/contract-startup-lock-gap.test.ts
)

(
  cd "$ROOT/eval"
  npm run typecheck
  npm run test:unit
  npm run test:graders
  npm run test:e2e
)
