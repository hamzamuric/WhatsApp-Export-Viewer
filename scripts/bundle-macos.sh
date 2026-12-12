#!/usr/bin/env bash
# Builds "WhatsApp Export Viewer.app" (macOS) without cargo-bundle.
#   ./scripts/bundle-macos.sh            -> target/release/bundle/WhatsApp Export Viewer.app
#   ./scripts/bundle-macos.sh --install  -> also copies it to /Applications
set -euo pipefail
cd "$(dirname "$0")/.."

# Apple Silicon only (no Intel build).
if [[ "$(uname -m)" != "arm64" ]]; then
  echo "This app is built for Apple Silicon Macs only." >&2
  exit 1
fi

NAME="WhatsApp Export Viewer"
BIN="wev"
ID="app.wev.viewer"
VERSION="$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')"
OUT="target/release/bundle/$NAME.app"

cargo build --release

rm -rf "$OUT"
mkdir -p "$OUT/Contents/MacOS" "$OUT/Contents/Resources"
cp "target/release/$BIN" "$OUT/Contents/MacOS/$BIN"
cp assets/icon.icns "$OUT/Contents/Resources/icon.icns"

cat > "$OUT/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleIdentifier</key><string>$ID</string>
  <key>CFBundleExecutable</key><string>$BIN</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

# Ad-hoc signature: required for the binary to run on Apple Silicon.
codesign --force --deep --sign - "$OUT"

echo "Built $OUT"
if [[ "${1:-}" == "--install" ]]; then
  rm -rf "/Applications/$NAME.app"
  cp -R "$OUT" "/Applications/$NAME.app"
  echo "Installed /Applications/$NAME.app"
fi
