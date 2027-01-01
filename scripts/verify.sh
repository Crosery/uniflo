#!/usr/bin/env bash
# Unified acceptance gate: format, lint, every adapter feature alone, tests.
#   scripts/verify.sh          # what CI runs
#   scripts/verify.sh --e2e    # + headless-Chrome check of the web demo (needs bun + Chrome, plus Python >=3.10 on Darwin/Linux)
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n==> %s\n' "$*"; }

step "frozen consumer benchmarks"
node scripts/check-benchmark.mjs

step "rustfmt"
cargo fmt --all -- --check

step "clippy (deny warnings)"
cargo clippy --workspace --all-targets -- -D warnings

step "each adapter feature builds alone"
features=$(sed -n '/^default = \[/,/\]/p' crates/uniflo-adapters/Cargo.toml | tr -d '[]" \t\n' | sed 's/^default=//' | tr ',' ' ')
RUSTFLAGS="-D warnings" cargo check -q -p uniflo-adapters --all-targets --no-default-features
for f in $features; do
  RUSTFLAGS="-D warnings" cargo check -q -p uniflo-adapters --all-targets --no-default-features --features "$f"
  printf '  %s ok\n' "$f"
done

step "branch invariants"
node scripts/check-branch-invariants.mjs

step "release packaging + third-party notices"
node scripts/check-dist.mjs
node scripts/third-party-notices.mjs --check

step "tests"
cargo test --workspace -q --no-fail-fast   # list every failing test binary in one run (CI on three OSes)

step "daemon release build + smoke test"
cargo build --release -q
exe=uniflo
[[ "${OS:-}" == "Windows_NT" ]] && exe=uniflo.exe
export UNIFLO_BIN="${UNIFLO_BIN:-${CARGO_TARGET_DIR:-target}/release/$exe}"
node scripts/daemon-smoke.mjs

if [[ "${1:-}" == "--e2e" ]]; then
  if [[ $(uname -s) == Darwin || $(uname -s) == Linux ]]; then
    step "read-only consumer benchmark (smoke)"
    proof=$(mktemp -d)
    python3 -IB benchmark/v1/run.py --seal 4414edfc992c48ba32451b7bf3b3f2f87117625fdef4748bd44d31b28a9e98e8 \
      --profile smoke "$UNIFLO_BIN" "$proof/smoke.json"
  fi

  step "web demo e2e (headless Chrome)"
  bun scripts/demo-e2e.mjs
fi

printf '\nverify: all checks passed\n'
