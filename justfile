default:
    @just --list

check:
    cargo fmt --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo test --locked --workspace

wf *args:
    cargo run -q -p wf-cli -- {{args}}
