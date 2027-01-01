#!/usr/bin/env bash
# package.sh: the macOS (Apple Silicon) packages of the GPUI client from one ship binary
# (gpui-client/PACKAGING.md §12):
#
#   Decibell.app                          the signed application bundle (with --kinds app)
#   Decibell-<v>-macos-arm64.zip          self-updating bundle archive (default)
#   Decibell-<v>-macos-arm64.dmg          drag-to-Applications disk image (default)
#   decibell-<v>-macos-arm64.dSYM.zip     detached DWARF symbols (when present in the binary)
#
#   packaging/macos/package.sh --binary target/aarch64-apple-darwin/release/decibell \
#       --out target/packages [--resources <dir with gifs.json>] [--kinds app,zip,dmg]
#
# From gpui-client/. The binary is checked first (packaging/check-ship.sh); the version comes
# from gpui-client/VERSION. On Apple Silicon macOS, stripping invalidates the linker signature and
# arm64 kills unsigned/broken Mach-O executables with SIGKILL, so the bundle is always signed
# (Developer ID + hardened runtime when APPLE_SIGNING_IDENTITY is set, ad-hoc otherwise) and
# verified with `codesign --verify --deep --strict`.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
client="$(cd "$here/../.." && pwd)"

binary="" out="" resources="" kinds="zip,dmg"
while [ $# -gt 0 ]; do
  case "$1" in
    --binary) [ $# -ge 2 ] || { echo "package.sh: --binary needs a path" >&2; exit 2; }; binary="$2"; shift 2 ;;
    --out) [ $# -ge 2 ] || { echo "package.sh: --out needs a directory" >&2; exit 2; }; out="$2"; shift 2 ;;
    --resources) [ $# -ge 2 ] || { echo "package.sh: --resources needs a directory" >&2; exit 2; }; resources="$2"; shift 2 ;;
    --kinds) [ $# -ge 2 ] || { echo "package.sh: --kinds needs a comma-separated list" >&2; exit 2; }; kinds="$2"; shift 2 ;;
    *) echo "package.sh: unknown argument $1" >&2; exit 2 ;;
  esac
done
[ -n "$binary" ] && [ -n "$out" ] || { echo "usage: package.sh --binary <decibell> --out <dir> [--resources <dir>] [--kinds app,zip,dmg]" >&2; exit 2; }
[ "$(uname -s)" = "Darwin" ] || { echo "package.sh: macOS packaging must run on Darwin" >&2; exit 1; }

version="$(tr -d '[:space:]' < "$client/VERSION")"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

"$client/packaging/check-ship.sh" "$binary" "$version"

# Extract detached DWARF symbols before stripping (if the binary carries DWARF).
dsym_name="decibell-$version-macos-arm64.dSYM"
dsym_dir="$work/$dsym_name"
if command -v dsymutil >/dev/null 2>&1; then
  dsymutil "$binary" -o "$dsym_dir" >/dev/null 2>&1 || true
  if [ -d "$dsym_dir/Contents/Resources/DWARF" ] && find "$dsym_dir/Contents/Resources/DWARF" -type f -print -quit | grep -q .; then
    rm -f "$out/$dsym_name.zip"
    ditto -c -k --keepParent "$dsym_dir" "$out/$dsym_name.zip"
    echo "package: $out/$dsym_name.zip"
  fi
fi

# Strip the shipped executable (note: this invalidates the linker signature; codesign runs below).
cp "$binary" "$work/decibell"
strip "$work/decibell"
chmod 0755 "$work/decibell"
uuid="$(otool -l "$work/decibell" | awk '/cmd LC_UUID/{found=1} found && $1=="uuid"{print $2; exit}')"
echo "package: decibell $version, LC_UUID ${uuid:-unknown}, $(stat -f %z "$work/decibell") bytes stripped"

python3 -I "$client/packaging/licenses.py" --target aarch64-apple-darwin --c-licenses "$client/vendor/ffmpeg" \
  --version "$version" --out "$work/THIRD_PARTY_LICENSES.md"

# Assemble Decibell.app.
app="$work/Decibell.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

sed "s|@VERSION@|$version|g" "$here/Info.plist.in" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" >/dev/null
printf 'APPL????' > "$app/Contents/PkgInfo"
install -m 0755 "$work/decibell" "$app/Contents/MacOS/decibell"

if [ -f "$client/assets/app/icon.icns" ]; then
  install -m 0644 "$client/assets/app/icon.icns" "$app/Contents/Resources/Decibell.icns"
elif [ -f "$client/assets/app/icon.png" ]; then
  iconset="$work/Decibell.iconset"
  mkdir -p "$iconset"
  src_png="$client/assets/app/icon.png"
  for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$src_png" --out "$iconset/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$src_png" --out "$iconset/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$iconset" -o "$app/Contents/Resources/Decibell.icns"
else
  echo "package.sh: neither assets/app/icon.icns nor assets/app/icon.png found" >&2
  exit 1
fi

printf '{"kind":"macos-app","version":"%s"}\n' "$version" > "$app/Contents/Resources/install.json"
if [ -n "$resources" ] && [ -f "$resources/gifs.json" ]; then
  install -m 0644 "$resources/gifs.json" "$app/Contents/Resources/gifs.json"
fi
install -m 0644 "$work/THIRD_PARTY_LICENSES.md" "$app/Contents/Resources/THIRD_PARTY_LICENSES.md"

# Sign the bundle: Developer ID + hardened runtime when configured, ad-hoc otherwise.
# Ad-hoc signing is required on Apple Silicon because `strip` invalidates the linker signature.
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  codesign --force --deep --options runtime --timestamp \
    --entitlements "$here/entitlements.plist" \
    --sign "$APPLE_SIGNING_IDENTITY" "$app"
else
  codesign --force --deep --sign - "$app"
fi
codesign --verify --deep --strict "$app"

# When notarisation credentials are configured, notarise and staple Decibell.app BEFORE
# zipping / creating the DMG so self-updated `.zip` installs carry a stapled ticket offline.
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ] && [ -n "${APPLE_NOTARY_KEY_PATH:-}" ] && [ -n "${APPLE_NOTARY_KEY_ID:-}" ] && [ -n "${APPLE_NOTARY_ISSUER_ID:-}" ]; then
  notary_zip="$work/Decibell-notary.zip"
  ditto -c -k --sequesterRsrc --keepParent "$app" "$notary_zip"
  xcrun notarytool submit "$notary_zip" \
    --key "$APPLE_NOTARY_KEY_PATH" \
    --key-id "$APPLE_NOTARY_KEY_ID" \
    --issuer "$APPLE_NOTARY_ISSUER_ID" \
    --wait
  xcrun stapler staple "$app"
  rm -f "$notary_zip"
fi

IFS=, read -r -a want <<< "$kinds"
for kind in "${want[@]}"; do
  case "$kind" in
    app)
      rm -rf "$out/Decibell.app"
      ditto "$app" "$out/Decibell.app"
      echo "package: $out/Decibell.app"
      ;;
    zip)
      zip_path="$out/Decibell-$version-macos-arm64.zip"
      rm -f "$zip_path"
      ditto -c -k --sequesterRsrc --keepParent "$app" "$zip_path"
      echo "package: $zip_path"
      ;;
    dmg)
      dmg_stage="$work/dmg"
      rm -rf "$dmg_stage"
      mkdir -p "$dmg_stage"
      ditto "$app" "$dmg_stage/Decibell.app"
      ln -s /Applications "$dmg_stage/Applications"
      dmg_path="$out/Decibell-$version-macos-arm64.dmg"
      hdiutil create -volname "Decibell $version" -srcfolder "$dmg_stage" -ov \
        -format UDZO -imagekey zlib-level=9 "$dmg_path"
      if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
        codesign --force --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$dmg_path"
        codesign --verify --strict "$dmg_path"
        if [ -n "${APPLE_NOTARY_KEY_PATH:-}" ] && [ -n "${APPLE_NOTARY_KEY_ID:-}" ] && [ -n "${APPLE_NOTARY_ISSUER_ID:-}" ]; then
          xcrun notarytool submit "$dmg_path" \
            --key "$APPLE_NOTARY_KEY_PATH" \
            --key-id "$APPLE_NOTARY_KEY_ID" \
            --issuer "$APPLE_NOTARY_ISSUER_ID" \
            --wait
          xcrun stapler staple "$dmg_path"
        fi
      fi
      echo "package: $dmg_path"
      ;;
    *) echo "package.sh: unknown kind $kind" >&2; exit 2 ;;
  esac
done
