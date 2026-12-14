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

## Запуск `browsehub-worker` (локально / Yandex MV3)

- **Управление на стороне Laravel:** `php artisan browsehub:workstation status|bind|start-profiles|stop-profiles|release-profiles|set-driver`
- **Переменные окружения демона:** `BROWSEHUB_SYNC_URL`, `BROWSEHUB_SYNC_TOKEN`, `BROWSEHUB_TRUSTED_CA_PEM` (путь к PEM-бандлу CA), `BROWSEHUB_SESSION_BROKER_MODE` (`auto` | `broker_only` | `browser_only`)
- **Установка политики и локального `.crx`** (policy `browsehub-extension.json`, native host `org.axiomasoft.browsehub`):
  ```sh
  sudo ./worker/packaging/install-yandex-policy.sh \
    --extension-id <32-char-id> \
    --dev-unpacked \
    --crx /path/to/browsehub-extension.crx
  ```
- **Запуск демона и профилей** (не используйте `profile-open` в процессе агента):
  ```sh
  browsehub-worker daemon --driver yandex_mv3 --interval-ms 3000 --max-open-profiles 10
  browsehub-worker doctor
  browsehub-worker profile-start <profile>|--all
  browsehub-worker profiles
  browsehub-worker sessions
  ```
