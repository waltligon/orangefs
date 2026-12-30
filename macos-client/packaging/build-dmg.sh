#!/bin/bash
# build-dmg.sh - wrap the installer package in a disk image.
#
#   ./build-dmg.sh [--sign "Developer ID Application: Org (TEAMID)"]
#                  [--notarize PROFILE]
#
# Optional secrets/env (skipped when empty):
#   OFS_MAC_SIGN_APP, OFS_MAC_NOTARY_PROFILE
#   OFS_MAC_NOTARY_KEY, OFS_MAC_NOTARY_KEY_ID, OFS_MAC_NOTARY_ISSUER
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
DIST="$HERE/dist"
SIGN="${OFS_MAC_SIGN_APP:-}"
NOTARY="${OFS_MAC_NOTARY_PROFILE:-}"
while [ $# -gt 0 ]; do
    case "$1" in
        --sign) SIGN="$2"; shift ;;
        --notarize) NOTARY="$2"; shift ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
    shift
done

PKG="$(ls -t "$DIST"/OrangeFS-Client-*.pkg 2>/dev/null | head -n 1)" || PKG=""
if [ -z "$PKG" ]; then
    "$HERE/build-pkg.sh"
    PKG="$(ls -t "$DIST"/OrangeFS-Client-*.pkg 2>/dev/null | head -n 1)" || PKG=""
    if [ -z "$PKG" ]; then
        echo "no .pkg produced (pkgbuild unavailable); dmg stage uses the package layout tarball"
        PKG="$(ls -t "$DIST"/OrangeFS-Client-*-pkgroot.tar.gz | head -n 1)"
    fi
fi
BASE="$(basename "$PKG")"
VERSION="${BASE#OrangeFS-Client-}"
VERSION="${VERSION%.pkg}"
VERSION="${VERSION%-pkgroot.tar.gz}"

STAGE="$DIST/dmg"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$PKG" "$STAGE/"
cp "$HERE/../README.md" "$STAGE/README.md"
cp "$HERE/uninstall.sh" "$STAGE/Uninstall OrangeFS Client.command"
chmod 0755 "$STAGE/Uninstall OrangeFS Client.command"
ln -s /Applications "$STAGE/Applications" 2>/dev/null || true

DMG="$DIST/OrangeFS-Client-$VERSION.dmg"
rm -f "$DMG"
if command -v hdiutil >/dev/null 2>&1; then
    hdiutil create -volname "OrangeFS Client" -srcfolder "$STAGE" -ov -format UDZO "$DMG"
    if [ -n "$SIGN" ]; then
        codesign --force --sign "$SIGN" "$DMG"
    fi
    if [ -n "$NOTARY" ]; then
        xcrun notarytool submit "$DMG" --keychain-profile "$NOTARY" --wait
        xcrun stapler staple "$DMG"
    elif [ -n "${OFS_MAC_NOTARY_KEY:-}" ] && [ -n "${OFS_MAC_NOTARY_KEY_ID:-}" ] && [ -n "${OFS_MAC_NOTARY_ISSUER:-}" ]; then
        KEYFILE="$(mktemp)"
        printf '%s\n' "$OFS_MAC_NOTARY_KEY" > "$KEYFILE"
        xcrun notarytool submit "$DMG" --key "$KEYFILE" --key-id "$OFS_MAC_NOTARY_KEY_ID" --issuer "$OFS_MAC_NOTARY_ISSUER" --wait
        rm -f "$KEYFILE"
        xcrun stapler staple "$DMG"
    else
        echo "notarization skipped (no profile or API key secrets)"
    fi
    echo "built $DMG"
else
    tar -C "$DIST" -czf "$DIST/OrangeFS-Client-$VERSION-dmg-stage.tar.gz" dmg
    echo "hdiutil not available (not macOS); wrote $DIST/OrangeFS-Client-$VERSION-dmg-stage.tar.gz"
fi
