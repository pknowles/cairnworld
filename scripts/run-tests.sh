#!/usr/bin/env bash
# Runs the whole test suite. The logs hold the telemetry of the run and are replaced by the next
# one. Test databases are managed by the tests themselves (store::TestDatabase).
set -euo pipefail

mkdir -p target/tmp
cargo test --no-run 2>&1 | tee target/tmp/build.log
cargo test 2>&1 | tee target/tmp/test.log
