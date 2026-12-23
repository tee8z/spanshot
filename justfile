set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# Apply rustfmt across the crate.
fmt:
    cargo fmt --all

# Format check, clippy and rustdoc (-D warnings), and tests across features.
check:
    cargo fmt --all -- --check
    cargo clippy --all-targets -- -D warnings
    cargo clippy --all-features --all-targets -- -D warnings
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
    cargo test
    cargo test --all-features

# Mutation testing over src/ with cargo-mutants.
[positional-arguments]
mutants *args:
    env -u CARGO_TARGET_DIR cargo mutants --test-tool nextest --all-features "$@"
