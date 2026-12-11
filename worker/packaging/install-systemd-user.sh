#!/usr/bin/env bash
set -euo pipefail

# Installs a systemd --user service for browsehub-worker daemon (no sudo required).
# Usage:
#   ./worker/packaging/install-systemd-user.sh \
#     --server https://hub.example.test \
#     --token "<WORKSTATION_TOKEN>" \
#     [--max-open-profiles 10] [--driver yandex_mv3|chromium_cdp] \
#     [--chromium-bin /usr/bin/chromium] [--memory-high 4G] [--memory-max 6G] [--enable]

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKER_BIN=$(cd "$SCRIPT_DIR/.." && pwd)/target/release/browsehub-worker

SERVER_URL=""
TOKEN=""
MAX_OPEN=10
INTERVAL_MS=2000
ENABLE_NOW=0
DRIVER=""
CHROMIUM_BIN=""
MEMORY_HIGH=""
MEMORY_MAX=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --server)
            SERVER_URL="$2"; shift 2 ;;
        --token)
            TOKEN="$2"; shift 2 ;;
        --bin)
            WORKER_BIN="$2"; shift 2 ;;
        --max-open-profiles)
            MAX_OPEN="$2"; shift 2 ;;
        --interval-ms)
            INTERVAL_MS="$2"; shift 2 ;;
        --driver)
            [[ $# -ge 2 ]] || { echo "--driver requires a value" >&2; exit 2; }
            DRIVER="$2"; shift 2 ;;
        --chromium-bin)
            [[ $# -ge 2 ]] || { echo "--chromium-bin requires a value" >&2; exit 2; }
            CHROMIUM_BIN="$2"; shift 2 ;;
        --memory-high)
            [[ $# -ge 2 ]] || { echo "--memory-high requires a value" >&2; exit 2; }
            MEMORY_HIGH="$2"; shift 2 ;;
        --memory-max)
            [[ $# -ge 2 ]] || { echo "--memory-max requires a value" >&2; exit 2; }
            MEMORY_MAX="$2"; shift 2 ;;
        --enable)
            ENABLE_NOW=1; shift ;;
        *)
            echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done

if [[ -z "$SERVER_URL" || -z "$TOKEN" ]]; then
    echo "Usage: $0 --server <URL> --token <TOKEN> [--max-open-profiles 10] [--driver yandex_mv3|chromium_cdp] [--chromium-bin <path>] [--memory-high <value>] [--memory-max <value>] [--enable]" >&2
    exit 2
fi

if [[ -n "$DRIVER" && "$DRIVER" != "yandex_mv3" && "$DRIVER" != "chromium_cdp" ]]; then
    echo "Invalid --driver '$DRIVER' (allowed: yandex_mv3, chromium_cdp)" >&2
    exit 2
fi

if [[ -n "$MEMORY_HIGH" && ! "$MEMORY_HIGH" =~ ^[[:alnum:].%]+$ ]]; then
    echo "Invalid --memory-high: '$MEMORY_HIGH'" >&2
    exit 2
fi

if [[ -n "$MEMORY_MAX" && ! "$MEMORY_MAX" =~ ^[[:alnum:].%]+$ ]]; then
    echo "Invalid --memory-max: '$MEMORY_MAX'" >&2
    exit 2
fi

if [[ ! -x "$WORKER_BIN" ]]; then
    echo "Binary not found: $WORKER_BIN. Build with: cd worker && cargo build --release --locked" >&2
    exit 1
fi

CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/browsehub"
UNIT_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
ENV_FILE="$CONFIG_DIR/worker.env"
UNIT_FILE="$UNIT_DIR/browsehub-worker.service"

mkdir -p "$CONFIG_DIR" "$UNIT_DIR"
chmod 700 "$CONFIG_DIR"

umask 077
cat > "$ENV_FILE" <<EOF
BROWSEHUB_SYNC_URL=${SERVER_URL}
BROWSEHUB_SYNC_TOKEN=${TOKEN}
DISPLAY=${DISPLAY:-:0}
EOF
if [[ -n "${WAYLAND_DISPLAY:-}" ]]; then
    echo "WAYLAND_DISPLAY=${WAYLAND_DISPLAY}" >> "$ENV_FILE"
fi
if [[ -n "${XDG_RUNTIME_DIR:-}" ]]; then
    echo "XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR}" >> "$ENV_FILE"
fi
if [[ -n "$DRIVER" ]]; then
    echo "BROWSEHUB_BROWSER_DRIVER=${DRIVER}" >> "$ENV_FILE"
fi
if [[ -n "$CHROMIUM_BIN" ]]; then
    echo "BROWSEHUB_CHROMIUM_BIN=${CHROMIUM_BIN}" >> "$ENV_FILE"
fi
chmod 600 "$ENV_FILE"

EXEC_START="${WORKER_BIN} daemon --interval-ms ${INTERVAL_MS} --max-open-profiles ${MAX_OPEN}"
if [[ -n "$DRIVER" ]]; then
    EXEC_START="${EXEC_START} --driver ${DRIVER}"
fi

{
    cat <<EOF
[Unit]
Description=BrowseHub Worker Daemon (proxy sync + browser profile supervisor)
After=graphical-session.target network-online.target

[Service]
Type=simple
EnvironmentFile=${ENV_FILE}
ExecStart=${EXEC_START}
Restart=on-failure
RestartSec=3
EOF
    if [[ -n "$MEMORY_HIGH" || -n "$MEMORY_MAX" ]]; then
        echo "MemoryAccounting=yes"
        if [[ -n "$MEMORY_HIGH" ]]; then
            echo "MemoryHigh=${MEMORY_HIGH}"
        fi
        if [[ -n "$MEMORY_MAX" ]]; then
            echo "MemoryMax=${MEMORY_MAX}"
        fi
    fi
    cat <<EOF

[Install]
WantedBy=default.target
EOF
} > "$UNIT_FILE"
chmod 644 "$UNIT_FILE"

echo "Installed:"
echo "  ENV:  $ENV_FILE (0600)"
echo "  UNIT: $UNIT_FILE"

if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload
    if [[ "$ENABLE_NOW" -eq 1 ]]; then
        systemctl --user enable --now browsehub-worker.service
        systemctl --user --no-pager status browsehub-worker.service || true
    else
        echo "To start the service run:"
        echo "  systemctl --user enable --now browsehub-worker.service"
    fi
fi
