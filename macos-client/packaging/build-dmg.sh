#!/bin/bash
# build-dmg.sh - wrap the installer package in a drag-to-install disk image.
#
#   ./build-dmg.sh [--sign "Developer ID Application: Org (TEAMID)"]
#                  [--notarize PROFILE]
#
# Builds the .pkg (via build-pkg.sh) if needed, then creates
# dist/OrangeFS-Client-<version>.dmg containing the .pkg, the README and a
# shortcut-style note. --notarize submits with notarytool using a stored
# keychain profile and staples the ticket.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
DIST="$HERE/dist"
SIGN=""
NOTARY=""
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
VERSION="$(basename "$PKG")"; VERSION="${VERSION#OrangeFS-Client-}"; VERSION="${VERSION%%.pkg*}"; VERSION="${VERSION%%-pkgroot*}"

STAGE="$DIST/dmg"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp "$PKG" "$STAGE/"
cp "$HERE/../README.md" "$STAGE/README.md"
ln -s /Applications "$STAGE/Applications" 2>/dev/null || true

DMG="$DIST/OrangeFS-Client-$VERSION.dmg"
rm -f "$DMG"
if command -v hdiutil >/dev/null 2>&1; then
    hdiutil create -volname "OrangeFS Client" -srcfolder "$STAGE" -ov -format UDZO "$DMG"
    [ -n "$SIGN" ] && codesign --force --sign "$SIGN" "$DMG"
    if [ -n "$NOTARY" ]; then
        xcrun notarytool submit "$DMG" --keychain-profile "$NOTARY" --wait
        xcrun stapler staple "$DMG"
    fi
    echo "built $DMG"
else
    tar -C "$DIST" -czf "$DIST/OrangeFS-Client-$VERSION-dmg-stage.tar.gz" dmg
    echo "hdiutil not available (not macOS); wrote $DIST/OrangeFS-Client-$VERSION-dmg-stage.tar.gz"
fi
