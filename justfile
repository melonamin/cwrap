# Show available recipes
_default:
    @just --list

# Format sources
fmt:
    cargo fmt

# Check formatting, lint and test against the fake runtime
check:
    cargo fmt --check
    cargo clippy --all-targets --all-features -- -D warnings
    cargo test --all-targets

# Test against the real Apple container runtime
e2e:
    CWRAP_E2E=1 cargo test --test apple_container -- --nocapture

# Install into ~/.cargo/bin
install:
    cargo install --path . --locked
