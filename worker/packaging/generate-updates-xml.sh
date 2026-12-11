#!/usr/bin/env bash
set -euo pipefail

# Generates updates.xml for ExtensionInstallForcelist.
# Usage:
#   ./worker/packaging/generate-updates-xml.sh --app-id <EXT_ID> --version <VER> --crx-url <URL>

EXT_ID=""
VERSION=""
CRX_URL=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --app-id)
            [[ $# -ge 2 ]] || { echo "--app-id requires a value" >&2; exit 2; }
            EXT_ID="$2"; shift 2 ;;
        --version)
            [[ $# -ge 2 ]] || { echo "--version requires a value" >&2; exit 2; }
            VERSION="$2"; shift 2 ;;
        --crx-url)
            [[ $# -ge 2 ]] || { echo "--crx-url requires a value" >&2; exit 2; }
            CRX_URL="$2"; shift 2 ;;
        *)
            echo "Unknown option: $1" >&2
            exit 2 ;;
    esac
done

if [[ -z "$EXT_ID" || -z "$VERSION" || -z "$CRX_URL" ]]; then
    echo "Usage: $0 --app-id <EXT_ID> --version <VERSION> --crx-url <CRX_URL>" >&2
    exit 2
fi

if ! [[ "$EXT_ID" =~ ^[a-p]{32}$ ]]; then
    echo "Invalid extension ID: expected 32 lowercase characters [a-p]" >&2
    exit 2
fi

if ! [[ "$VERSION" =~ ^[0-9]+(\.[0-9]+){1,3}$ ]]; then
    echo "Invalid extension version: expected N.N[.N[.N]]" >&2
    exit 2
fi

if [[ "$CRX_URL" =~ [[:space:]\'\"\\[:cntrl:]] ]] || ! [[ "$CRX_URL" =~ ^(https://[^/]+/|http://(127\.0\.0\.1|localhost)(:[0-9]+)?/).+ ]]; then
    echo "Invalid --crx-url: only https:// or loopback http://127.0.0.1|localhost URLs are allowed" >&2
    exit 2
fi

python3 -c '
import sys
from xml.sax.saxutils import quoteattr

ext_id, crx_url, version = sys.argv[1], sys.argv[2], sys.argv[3]
print("<?xml version=\x271.0\x27 encoding=\x27UTF-8\x27?>")
print("<gupdate xmlns=\x27http://www.google.com/update2/response\x27 protocol=\x272.0\x27>")
print(f"  <app appid={quoteattr(ext_id)}>")
print(f"    <updatecheck codebase={quoteattr(crx_url)} version={quoteattr(version)} />")
print("  </app>")
print("</gupdate>")
' "$EXT_ID" "$CRX_URL" "$VERSION"
