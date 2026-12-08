# quad-explorer

Lightweight multi-pane file manager for Windows, written in Rust. See [docs/architecture.md](docs/architecture.md) for the design, safety rules, and performance budgets.

## Building & Testing

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --release --locked
cargo build --release --locked
```

## Configuration & Persistence

- **Settings & saved folder sets:** `%APPDATA%\quad-explorer\settings.toml`
- **Session state:** `%LOCALAPPDATA%\quad-explorer\session.toml`
- **Logs:** `%LOCALAPPDATA%\quad-explorer\logs\quad-explorer.log`
- **Portable mode:** if `settings.toml` exists next to `quad-explorer.exe`, settings, session state, and logs all live next to the executable.

## Performance & Soak Verification

```sh
# Create local synthetic fixtures (1k, 10k, 100k, icons)
cargo xtask fixtures

# Run the §5 performance budgets locally (exact targets)
cargo xtask perf

# Run the CI soak variant (B10, 2,000 iterations)
cargo xtask soak --iterations 2000

# Run the full pre-release soak locally (100,000 iterations or 24 hours)
cargo xtask soak --iterations 100000
cargo xtask soak --hours 24

# Run soak with the optional Windows shell context menu enabled (reported separately)
cargo xtask soak --iterations 2000 --windows-menu
```
