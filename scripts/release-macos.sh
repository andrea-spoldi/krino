#!/usr/bin/env bash
# Builds a KrinoLM release on macOS: the app (.app + .dmg, ad-hoc signed) and
# the `krino` CLI, into dist/<version>/ with SHA-256 checksums.
#
#   scripts/release-macos.sh            # universal (Apple silicon + Intel)
#   scripts/release-macos.sh --native   # this Mac's architecture only, faster
#
# Ad-hoc signing ("-" in tauri.conf.json) is enough to run on Apple silicon,
# but it is not a Developer ID: a .dmg downloaded on another Mac is blocked by
# Gatekeeper until the user allows it (see README, "Release").
set -euo pipefail

[ "$(uname -s)" = "Darwin" ] || { echo "Run this on macOS." >&2; exit 1; }

ARCH=universal
case "${1:-}" in
  "") ;;
  --native) ARCH=native ;;
  *) echo "usage: $0 [--native]" >&2; exit 2 ;;
esac

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="$ROOT/crates/krinolm-app"
CONF="$APP_DIR/src-tauri/tauri.conf.json"
VERSION="$(sed -n 's/^  "version": "\(.*\)",$/\1/p' "$CONF")"
[ -n "$VERSION" ] || { echo "cannot read the version from $CONF" >&2; exit 1; }
OUT="$ROOT/dist/$VERSION"

for tool in cargo npm rustup codesign shasum; do
  command -v "$tool" >/dev/null || { echo "missing: $tool" >&2; exit 1; }
done

if [ "$ARCH" = universal ]; then
  TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
  rustup target add "${TARGETS[@]}" >/dev/null
  TAURI_TARGET=(--target universal-apple-darwin)
  BUNDLE="$ROOT/target/universal-apple-darwin/release/bundle"
else
  TARGETS=()
  TAURI_TARGET=()
  BUNDLE="$ROOT/target/release/bundle"
fi

echo "==> KrinoLM $VERSION ($ARCH)"
cd "$ROOT"
cargo test --quiet

echo "==> desktop app"
cd "$APP_DIR"
npm ci
npm test
npm run tauri build -- ${TAURI_TARGET[@]+"${TAURI_TARGET[@]}"}

echo "==> CLI"
cd "$ROOT"
mkdir -p "$OUT"
if [ "$ARCH" = universal ]; then
  for t in "${TARGETS[@]}"; do cargo build --release -p krinolm-cli --target "$t"; done
  lipo -create -output "$OUT/krino" \
    "target/aarch64-apple-darwin/release/krino" "target/x86_64-apple-darwin/release/krino"
else
  cargo build --release -p krinolm-cli
  cp target/release/krino "$OUT/krino"
fi
codesign --force --sign - "$OUT/krino"
tar -C "$OUT" -czf "$OUT/krino-$VERSION-macos-$ARCH.tar.gz" krino
rm "$OUT/krino"

echo "==> checks"
APP="$BUNDLE/macos/KrinoLM.app"
DMG="$(ls "$BUNDLE"/dmg/*.dmg)"
codesign --verify --deep --strict "$APP"
SIG="$(codesign -dv "$APP" 2>&1)"
grep -q "Signature=adhoc" <<<"$SIG" \
  || { echo "the app is not ad-hoc signed" >&2; exit 1; }
ENT="$(codesign -d --entitlements - "$APP" 2>/dev/null)"
grep -q "automation.apple-events" <<<"$ENT" \
  || { echo "missing Apple Events entitlement: the launcher would not work" >&2; exit 1; }
/usr/libexec/PlistBuddy -c "Print :NSAppleEventsUsageDescription" "$APP/Contents/Info.plist" >/dev/null \
  || { echo "missing NSAppleEventsUsageDescription in Info.plist" >&2; exit 1; }

cp "$DMG" "$OUT/KrinoLM-$VERSION-macos-$ARCH.dmg"
(cd "$OUT" && shasum -a 256 ./*.dmg ./*.tar.gz > SHA256SUMS)

echo
echo "Done: $OUT"
ls -lh "$OUT"
