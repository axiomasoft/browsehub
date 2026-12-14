#!/usr/bin/env bash
set -euo pipefail

# Installs managed Yandex Browser policy for force-installing the BrowseHub MV3 extension.
# Usage:
#   sudo ./worker/packaging/install-yandex-policy.sh \
#     --extension-id <32-char-id> \
#     --policy-name browsehub-extension \
#     --update-url https://hub.example.test/browsehub-extension/updates.xml

EXT_ID=""
POLICY_NAME="browsehub-extension"
NATIVE_HOST="org.axiomasoft.browsehub"
UPDATE_URL=""
DEV_UNPACKED=0
POLICY_DIR="/etc/opt/yandex/browser/policies/managed"
CRX_PATH=""
CRX_ONLY=0
EXT_DIR="/usr/share/YandexBrowser/extensions"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --extension-id)
            [[ $# -ge 2 ]] || { echo "--extension-id requires a value" >&2; exit 2; }
            EXT_ID="$2"; shift 2 ;;
        --policy-name)
            [[ $# -ge 2 ]] || { echo "--policy-name requires a value" >&2; exit 2; }
            POLICY_NAME="$2"; shift 2 ;;
        --native-host)
            [[ $# -ge 2 ]] || { echo "--native-host requires a value" >&2; exit 2; }
            NATIVE_HOST="$2"; shift 2 ;;
        --update-url)
            [[ $# -ge 2 ]] || { echo "--update-url requires a value" >&2; exit 2; }
            UPDATE_URL="$2"; shift 2 ;;
        --dev-unpacked)
            DEV_UNPACKED=1; shift ;;
        --policy-dir)
            [[ $# -ge 2 ]] || { echo "--policy-dir requires a value" >&2; exit 2; }
            POLICY_DIR="$2"; shift 2 ;;
        --crx)
            [[ $# -ge 2 ]] || { echo "--crx requires a .crx path" >&2; exit 2; }
            CRX_PATH="$2"; shift 2 ;;
        --crx-only)
            CRX_ONLY=1; shift ;;
        --extensions-dir)
            [[ $# -ge 2 ]] || { echo "--extensions-dir requires a directory path" >&2; exit 2; }
            EXT_DIR="$2"; shift 2 ;;
        *)
            echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done

if [[ -z "$EXT_ID" ]] || ! [[ "$EXT_ID" =~ ^[a-p]{32}$ ]]; then
    echo "--extension-id is required and must be 32 lowercase characters [a-p]" >&2
    exit 2
fi

publish_local_crx() (
    if [[ ! -f "$CRX_PATH" ]]; then
        echo "CRX file not found: $CRX_PATH" >&2
        exit 1
    fi
    mkdir -p "$EXT_DIR"
    ext_dir=$(cd "$EXT_DIR" && pwd)
    tmp_crx=$(mktemp "$ext_dir/.${POLICY_NAME}-crx.XXXXXX")
    tmp_descriptor=""
    cleanup() {
        if [[ -n "${tmp_crx}" ]]; then rm -f -- "$tmp_crx"; fi
        if [[ -n "${tmp_descriptor}" ]]; then rm -f -- "$tmp_descriptor"; fi
    }
    trap cleanup EXIT
    cp -- "$CRX_PATH" "$tmp_crx"
    version=$(python3 - "$tmp_crx" "$EXT_ID" <<'PY'
import base64, hashlib, json, re, sys, zipfile
try:
    with open(sys.argv[1], 'rb') as package:
        if package.read(8) != b'Cr24\x03\x00\x00\x00':
            raise ValueError('expected CRX3 package')
        with zipfile.ZipFile(package) as archive:
            manifest = json.loads(archive.read('manifest.json'))
    key = base64.b64decode(manifest['key'], validate=True)
    identifier = hashlib.sha256(key).hexdigest()[:32].translate(
        str.maketrans('0123456789abcdef', 'abcdefghijklmnop')
    )
    if identifier != sys.argv[2]:
        raise ValueError('manifest key does not match --extension-id')
    version = manifest['version']
    if not re.fullmatch(r'(?:0|[1-9][0-9]{0,4})(?:\.(?:0|[1-9][0-9]{0,4})){0,3}', version):
        raise ValueError('invalid manifest version')
    print(version)
except (OSError, KeyError, TypeError, ValueError, zipfile.BadZipFile) as error:
    sys.exit(f'Invalid CRX package: {error}')
PY
    )
    crx_dest="$ext_dir/${POLICY_NAME}-${version}.crx"
    chmod 0644 "$tmp_crx"
    if [[ -e "$crx_dest" ]]; then
        if ! cmp -s -- "$tmp_crx" "$crx_dest"; then
            echo "Cannot overwrite $crx_dest with different content; bump version." >&2
            exit 1
        fi
    else
        mv -f -- "$tmp_crx" "$crx_dest"
        tmp_crx=""
    fi
    chmod 0644 "$crx_dest"

    tmp_descriptor=$(mktemp "$ext_dir/.${POLICY_NAME}-descriptor.XXXXXX")
    python3 -c '
import json, sys
print(json.dumps({"external_crx": sys.argv[1], "external_version": sys.argv[2]}, indent=2))
' "$crx_dest" "$version" > "$tmp_descriptor"
    chmod 0644 "$tmp_descriptor"
    mv -f -- "$tmp_descriptor" "$ext_dir/$EXT_ID.json"
    tmp_descriptor=""
    echo "Installed external_crx: $ext_dir/$EXT_ID.json (v$version)"
)

if [[ "$CRX_ONLY" -eq 1 ]]; then
    if [[ -z "$CRX_PATH" || -n "$UPDATE_URL" || "$DEV_UNPACKED" -eq 1 ]]; then
        echo "Use --crx-only with --crx only (without --update-url or --dev-unpacked)." >&2
        exit 2
    fi
    publish_local_crx
    exit 0
fi

if [[ "$DEV_UNPACKED" -eq 0 ]]; then
    if [[ -z "$UPDATE_URL" ]]; then
        echo "Provide --update-url (https:// or loopback http://127.0.0.1|localhost) or --dev-unpacked." >&2
        exit 2
    fi
    if [[ "$UPDATE_URL" =~ [[:space:]\'\"\\[:cntrl:]] ]] || ! [[ "$UPDATE_URL" =~ ^(https://[^/]+/|http://(127\.0\.0\.1|localhost)(:[0-9]+)?/).+ ]]; then
        echo "Invalid --update-url: only https:// or loopback http://127.0.0.1|localhost allowed." >&2
        exit 2
    fi
fi

if [[ -n "$CRX_PATH" ]]; then
    publish_local_crx
fi

mkdir -p "$POLICY_DIR"
tmp_policy=$(mktemp "$POLICY_DIR/.${POLICY_NAME}.json.XXXXXX")
trap 'rm -f "$tmp_policy"' EXIT
python3 -c '
import json, sys
ext_id, url, dev_unpacked, native_host = sys.argv[1], sys.argv[2], sys.argv[3] == "1", sys.argv[4]
policy = {
    "NativeMessagingBlocklist": ["*"],
    "NativeMessagingAllowlist": [native_host],
    "WebRtcIPHandling": "disable_non_proxied_udp",
    "QuicAllowed": False,
    "DnsOverHttpsMode": "off",
    "NetworkPredictionOptions": 2,
    "BackgroundModeEnabled": False,
    "SyncDisabled": True,
    "CloudDocumentsDisabled": True,
    "DefaultNotificationsSetting": 2,
    "DefaultPopupsSetting": 2,
    "DefaultGeolocationSetting": 2,
    "AudioCaptureAllowed": False,
    "VideoCaptureAllowed": False,
    "MetricsReportingEnabled": False,
    "TranslateEnabled": False,
    "SpellcheckEnabled": False,
    "AutofillAddressEnabled": False,
    "AutofillCreditCardEnabled": False,
    "PasswordManagerEnabled": False,
    "PromotionalTabsEnabled": False,
    "WelcomePageOnOSUpgradeEnabled": False,
    "DefaultBrowserSettingEnabled": False,
    "EnableMediaRouter": False,
    "DiskCacheSize": 33554432,
    "HighEfficiencyModeEnabled": True,
    "HardwareAccelerationModeEnabled": False,
}
if dev_unpacked:
    policy["ExtensionInstallAllowlist"] = [ext_id]
else:
    policy["ExtensionInstallForcelist"] = [f"{ext_id};{url}"]
    policy["ExtensionSettings"] = {ext_id: {
        "installation_mode": "force_installed",
        "update_url": url,
        "override_update_url": True,
    }}
print(json.dumps(policy, ensure_ascii=False, indent=2))
' "$EXT_ID" "$UPDATE_URL" "$DEV_UNPACKED" "$NATIVE_HOST" > "$tmp_policy"
chmod 0644 "$tmp_policy"
mv -f "$tmp_policy" "$POLICY_DIR/${POLICY_NAME}.json"
trap - EXIT
echo "Installed policy: $POLICY_DIR/${POLICY_NAME}.json"
