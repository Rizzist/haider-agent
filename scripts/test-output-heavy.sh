#!/usr/bin/env bash
# Exhaustive output proofs, separate from the default CI shard's 900s budget.
set -euo pipefail
export HAIDER_DISCOVERY_DISABLED=1
export RUST_MIN_STACK="${RUST_MIN_STACK:-8388608}"
cargo test --locked -p haider-tools --test output_proofs _heavy -- \
  --ignored --nocapture --test-threads=4
cargo test --locked -p haider-tools --lib \
  every_capture_test_context_retains_cargo_text_without_parsing_counts -- \
  --ignored --nocapture --test-threads=4
