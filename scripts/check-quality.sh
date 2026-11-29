#!/usr/bin/env bash
set -euo pipefail

cargo fmt --check
export DATABASE_URL=sqlite://target/sqlx-schema.sqlite
cargo sqlx database setup --source migrations
# One compile lints, checks every query against the schema and writes the queries' metadata, which must be what is
# committed in .sqlx: `cargo sqlx prepare --check` and Clippy would each compile everything. The queries are checked
# only when their crate compiles, hence the touch.
rm -rf target/sqlx-queries
mkdir -p target/sqlx-queries
touch src/lib.rs src/main.rs
SQLX_OFFLINE=false SQLX_OFFLINE_DIR="$PWD/target/sqlx-queries" cargo clippy --all-targets -- -D warnings
diff -r --strip-trailing-cr .sqlx target/sqlx-queries ||
  { echo "The committed query metadata is out of date: run cargo sqlx prepare -- --all-targets" >&2; exit 1; }
cargo clippy --lib --no-default-features --features hydrate --target wasm32-unknown-unknown -- -D warnings
cargo fmt --manifest-path xtask/Cargo.toml --check
cargo clippy --manifest-path xtask/Cargo.toml --target-dir target -- -D warnings
cargo xtask quality
