# BrowseHub

BrowseHub is a modular workstation browser automation and control-plane system consisting of:

- **`worker/`**: Rust workspace (`browsehub-core` library and `browsehub-worker` daemon/CLI), MV3 browser extension, and deployment packaging templates.
- **`packages/`**: Laravel / Packman control-plane packages (`axiomasoft/browsehub-core`, `axiomasoft/browsehub-filament`, `axiomasoft/browsehub-proxyma-bridge`).

## Quick Check (`browsehub-core`)

```sh
cd worker
cargo test -p browsehub-core
cargo clippy -p browsehub-core -- -D warnings
cargo check -p browsehub-core --no-default-features
cargo check -p browsehub-core --target x86_64-pc-windows-gnu
```
