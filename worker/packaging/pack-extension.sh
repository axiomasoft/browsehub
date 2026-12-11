#!/usr/bin/env bash
set -euo pipefail

# Packages the neutral BrowseHub MV3 extension into a signed .crx and generates updates.xml.
# Usage:
#   ./worker/packaging/pack-extension.sh \
#     --key /secure/path/extension.pem \
#     --id <32-char-extension-id> \
#     --name "BrowseHub Worker" \
#     --version 1.0.0 \
#     --native-host org.axiomasoft.browsehub \
#     --host-permissions-json '["https://portal.example.test/*","http://127.0.0.1/*"]' \
#     --base-url https://hub.example.test/browsehub-extension \
#     --out-dir /tmp/browsehub-ext-out

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKER_DIR=$(cd "$SCRIPT_DIR/.." && pwd)
EXT_DIR="$WORKER_DIR/extension"

KEY_PATH=""
EXPECTED_EXT_ID=""
APP_NAME="BrowseHub Worker"
VERSION="1.0.0"
NATIVE_HOST="org.axiomasoft.browsehub"
HOST_PERMISSIONS_JSON='["http://127.0.0.1/*"]'
OUT_DIR=""
BASE_URL=""
BROWSER="/usr/bin/yandex-browser"
ALLOW_ALL_URLS=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --key)
            [[ $# -ge 2 ]] || { echo "--key requires a path to a .pem file" >&2; exit 2; }
            KEY_PATH="$2"; shift 2 ;;
        --id)
            [[ $# -ge 2 ]] || { echo "--id requires an extension ID" >&2; exit 2; }
            EXPECTED_EXT_ID="$2"; shift 2 ;;
        --name)
            [[ $# -ge 2 ]] || { echo "--name requires an app name" >&2; exit 2; }
            APP_NAME="$2"; shift 2 ;;
        --version)
            [[ $# -ge 2 ]] || { echo "--version requires a version string" >&2; exit 2; }
            VERSION="$2"; shift 2 ;;
        --native-host)
            [[ $# -ge 2 ]] || { echo "--native-host requires a host name" >&2; exit 2; }
            NATIVE_HOST="$2"; shift 2 ;;
        --host-permissions-json)
            [[ $# -ge 2 ]] || { echo "--host-permissions-json requires a JSON array" >&2; exit 2; }
            HOST_PERMISSIONS_JSON="$2"; shift 2 ;;
        --out-dir)
            [[ $# -ge 2 ]] || { echo "--out-dir requires a directory path" >&2; exit 2; }
            OUT_DIR="$2"; shift 2 ;;
        --base-url)
            [[ $# -ge 2 ]] || { echo "--base-url requires a URL" >&2; exit 2; }
            BASE_URL="${2%/}"; shift 2 ;;
        --browser)
            [[ $# -ge 2 ]] || { echo "--browser requires a browser binary path" >&2; exit 2; }
            BROWSER="$2"; shift 2 ;;
        --allow-all-urls)
            ALLOW_ALL_URLS=1; shift ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2 ;;
    esac
done

if [[ -z "$KEY_PATH" || -z "$EXPECTED_EXT_ID" || -z "$BASE_URL" || -z "$OUT_DIR" ]]; then
    echo "Usage: $0 --key <PEM> --id <EXT_ID> --base-url <URL> --out-dir <DIR> [--name <NAME>] [--version <VER>] [--native-host <HOST>] [--host-permissions-json <JSON>] [--browser <PATH>]" >&2
    exit 2
fi

if [[ ! -f "$KEY_PATH" ]]; then
    echo "Private key not found: $KEY_PATH" >&2
    exit 1
fi

if [[ ! -x "$BROWSER" ]]; then
    echo "Browser executable not found: $BROWSER" >&2
    exit 1
fi

read -r ACTUAL_EXT_ID PUBLIC_KEY_B64 < <(python3 -c '
import base64, hashlib, subprocess, sys
der = subprocess.check_output(
    ["openssl", "rsa", "-in", sys.argv[1], "-pubout", "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
digest = hashlib.sha256(der).hexdigest()[:32]
ext_id = "".join(chr(ord("a") + int(c, 16)) for c in digest)
pub_b64 = base64.b64encode(der).decode("ascii")
print(ext_id, pub_b64)
' "$KEY_PATH")

if [[ "$ACTUAL_EXT_ID" != "$EXPECTED_EXT_ID" ]]; then
    echo "Error: key $KEY_PATH derives ID '$ACTUAL_EXT_ID', expected '$EXPECTED_EXT_ID'" >&2
    exit 1
fi

python3 -c '
import json, sys
perms = json.loads(sys.argv[1])
allow_all = sys.argv[2] == "1"
if not isinstance(perms, list) or not all(isinstance(x, str) for x in perms):
    sys.exit("host-permissions-json must be a JSON array of strings")
if not allow_all and "<all_urls>" in perms:
    sys.exit("Error: <all_urls> is forbidden in release builds")
' "$HOST_PERMISSIONS_JSON" "$ALLOW_ALL_URLS"

TMP_DIR=$(mktemp -d)
PUBLISH_DIR=""
trap 'rm -rf "$TMP_DIR" ${PUBLISH_DIR:+"$PUBLISH_DIR"}' EXIT

mkdir -p "$TMP_DIR/browsehub-extension"
cp -a "$EXT_DIR/." "$TMP_DIR/browsehub-extension/"
rm -f "$TMP_DIR/browsehub-extension/manifest.template.json"

"$SCRIPT_DIR/generate-updates-xml.sh" \
    --app-id "$ACTUAL_EXT_ID" \
    --version "$VERSION" \
    --crx-url "${BASE_URL}/browsehub-extension.crx" > "$TMP_DIR/updates.xml"

python3 - "$EXT_DIR/manifest.template.json" "$TMP_DIR/browsehub-extension/manifest.json" \
    "$APP_NAME" "$VERSION" "$PUBLIC_KEY_B64" "$HOST_PERMISSIONS_JSON" "${BASE_URL}/updates.xml" \
    "$TMP_DIR/browsehub-extension/background.js" "$NATIVE_HOST" <<'PY'
import json, sys
from pathlib import Path

tpl_path, out_manifest, app_name, version, pub_key, host_perms_json, update_url, bg_path, native_host = sys.argv[1:10]
tpl = Path(tpl_path).read_text(encoding="utf-8")
rendered = (
    tpl.replace("{{APP_NAME}}", app_name)
       .replace("{{VERSION}}", version)
       .replace("{{PUBLIC_KEY}}", pub_key)
       .replace("{{HOST_PERMISSIONS_JSON}}", host_perms_json)
)
manifest = json.loads(rendered)
manifest["update_url"] = update_url
Path(out_manifest).write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

bg = Path(bg_path)
bg_text = bg.read_text(encoding="utf-8")
bg.write_text(bg_text.replace("__BROWSEHUB_NATIVE_HOST__", native_host), encoding="utf-8")
PY

"$BROWSER" --user-data-dir="$TMP_DIR/browser-profile" \
    --pack-extension="$TMP_DIR/browsehub-extension" \
    --pack-extension-key="$KEY_PATH" >/dev/null 2>&1

if [[ ! -f "$TMP_DIR/browsehub-extension.crx" ]]; then
    echo "Error: browser did not produce $TMP_DIR/browsehub-extension.crx" >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
PUBLISH_DIR=$(mktemp -d "$OUT_DIR/.crx-release.XXXXXX")
install -m 0644 "$TMP_DIR/browsehub-extension.crx" "$PUBLISH_DIR/browsehub-extension.crx"
install -m 0644 "$TMP_DIR/updates.xml" "$PUBLISH_DIR/updates.xml"
mv -f "$PUBLISH_DIR/browsehub-extension.crx" "$OUT_DIR/browsehub-extension.crx"
mv -f "$PUBLISH_DIR/updates.xml" "$OUT_DIR/updates.xml"

echo "Built extension:"
echo "  EXT_ID:      $ACTUAL_EXT_ID"
echo "  VERSION:     $VERSION"
echo "  NATIVE_HOST: $NATIVE_HOST"
echo "  CRX:         $OUT_DIR/browsehub-extension.crx"
echo "  UPDATES_XML: $OUT_DIR/updates.xml"
