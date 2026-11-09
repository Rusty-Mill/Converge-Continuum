# Converge-Continuum

A standalone Rust workspace for Converge Continuum. The initial CLI summarizes
newline-delimited Git numstat captures; see [the baseline guide](docs/rusty-mill-baseline.md)
for the input contract and historical pilot.

## Validate the workspace

Install [rustup](https://rustup.rs/), then run these commands from the repository
root. `rust-toolchain.toml` pins Rust 1.99.1 with rustfmt and Clippy; rustup installs
that toolchain when first used. Local validation and Linux/Windows CI use the
same pin. Toolchain updates must change this file and pass the acceptance checks.

```sh
rustup show active-toolchain
rustc --version
cargo --version
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --workspace --all-targets --locked
cargo test --workspace --locked
```

For a fixed CLI smoke check in Bash or Git Bash:

```sh
cargo run --locked --quiet -p continuum-baseline < crates/continuum-baseline/tests/fixtures/mixed.numstat
```

Expected stdout:

```text
paths=3
binary_paths=1
lines_added=12
lines_deleted=3
```

The integration tests also verify empty input, CRLF and unterminated rows,
large counts, and malformed rows that must fail without a partial report.
