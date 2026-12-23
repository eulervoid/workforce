default:
    @just --list

check:
    cargo fmt --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo nextest run --locked --workspace --no-fail-fast

wf *args:
    cargo run -q -p wf-cli -- {{args}}
