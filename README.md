# Relay

**A native Windows terminal built with Rust and GPUI.**

Relay uses ConPTY on Windows x64 and supports local shells, SSH connections, and an integrated SFTP browser.

## Build and run on Windows

Install the x64 MSVC Rust toolchain, Visual Studio C++ build tools, and a Windows SDK. From the repository root:

```powershell
cargo build --release --locked --manifest-path native-desktop/Cargo.toml -p relay
& native-desktop/target/release/relay.exe
```

See the [native desktop guide](native-desktop/README.md) for profiles, configuration, keyboard shortcuts, and tests. The project is distributed under the [MIT license](LICENSE).
