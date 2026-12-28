#!/bin/bash
# Build RollVault and prepare a team release: the DMG plus latest.json, the
# manifest the app reads from Settings > Updates > Team update link.
#
#   scripts/release.sh <download-base-url> ["release notes"]
#
# Example:
#   scripts/release.sh https://nas.local/rollvault "Day report, clip search"
#
# Upload both files from release/<version>/ to <download-base-url>/ and give
# the team the link to latest.json. The app only shows the download link; it
# never installs anything by itself.
set -euo pipefail
cd "$(dirname "$0")/.."

BASE="${1:-}"
NOTES="${2:-}"
if [ -z "$BASE" ]; then
  echo "usage: scripts/release.sh <download-base-url> [\"release notes\"]" >&2
  exit 2
fi

case "$BASE" in
  https://*) ;;
  *)
    echo "The download URL must start with https:// (the app refuses anything else)." >&2
    exit 2
    ;;
esac

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export PATH="$HOME/.local/bin:$PATH"

VERSION=$(node -p "require('./package.json').version")
npm run tauri build

DMG_NAME="RollVault_${VERSION}_aarch64.dmg"
DMG="target/release/bundle/dmg/${DMG_NAME}"
OUT="release/${VERSION}"
mkdir -p "$OUT"
cp "$DMG" "$OUT/"
SHA=$(shasum -a 256 "$OUT/$DMG_NAME" | cut -d' ' -f1)

python3 -I - "$VERSION" "${BASE%/}/${DMG_NAME}" "$SHA" "$NOTES" > "$OUT/latest.json" <<'PY'
import json, sys
version, url, sha, notes = sys.argv[1:5]
print(json.dumps({"version": version, "url": url, "sha256": sha, "notes": notes}, indent=2, ensure_ascii=False))
PY

echo
echo "Release ${VERSION} ready in ${OUT}/"
echo "  ${DMG_NAME}  sha256 ${SHA}"
echo "  latest.json -> url ${BASE%/}/${DMG_NAME}"
