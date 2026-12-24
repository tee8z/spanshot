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

# Repeat the suite in fresh processes with new property seeds.
flake runs="20":
    for ((i=1; i<={{runs}}; i++)); do cargo test -q --all-features --lib --tests; done

# Keep generated inputs separate from the checked-in seed corpus.
fuzz runs="10000":
    mkdir -p fuzz/corpus/jsonl
    cargo fuzz run jsonl fuzz/corpus/jsonl tests/seeds -- -runs={{runs}} -max_len=8192
