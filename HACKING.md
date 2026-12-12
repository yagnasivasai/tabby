# Contributing to Relay

The [native desktop guide](native-desktop/README.md) covers Windows prerequisites and development commands.

Run formatting and workspace checks from the repository root:

```powershell
cargo fmt --all --check --manifest-path native-desktop/Cargo.toml
cargo test --locked --workspace --manifest-path native-desktop/Cargo.toml
```
