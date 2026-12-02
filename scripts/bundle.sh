#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="IceRust"
BUNDLE_ID="${ICE_RUST_BUNDLE_ID:-dev.wstki.IceRust}"
PROFILE="${1:-release}"
if [[ -n "${ICE_RUST_SIGN_IDENTITY:-}" ]]; then
  SIGN_IDENTITY="$ICE_RUST_SIGN_IDENTITY"
elif security find-identity -v -p codesigning 2>/dev/null | grep -q '"IceRust Dev"'; then
  SIGN_IDENTITY="IceRust Dev"
else
  SIGN_IDENTITY="-"
fi

cd "$ROOT"

if [[ "$PROFILE" == "release" ]]; then
  cargo build --release
  BIN_PATH="$ROOT/target/release/ice-rust"
else
  cargo build
  BIN_PATH="$ROOT/target/debug/ice-rust"
fi

APP_DIR="$ROOT/target/bundle/${APP_NAME}.app"
CONTENTS="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS/MacOS"

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR"

cp "$BIN_PATH" "$MACOS_DIR/$APP_NAME"
chmod +x "$MACOS_DIR/$APP_NAME"

cat > "$CONTENTS/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>${APP_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>15.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>IceRust captures menu bar item icons on demand to render the floating Ice Bar.</string>
</dict>
</plist>
EOF

# Stable local signature: use a named dev cert if provided, else ad-hoc with explicit identifier.
if [[ "$SIGN_IDENTITY" == "-" ]]; then
  codesign --force --deep --sign - --identifier "$BUNDLE_ID" "$APP_DIR"
else
  codesign --force --deep --sign "$SIGN_IDENTITY" --identifier "$BUNDLE_ID" "$APP_DIR"
fi

BIN_SIZE="$(du -sh "$MACOS_DIR/$APP_NAME" | awk '{print $1}')"
APP_SIZE="$(du -sh "$APP_DIR" | awk '{print $1}')"
SIGN_LABEL="ad-hoc (TCC resets on rebuild; run ./scripts/setup-signing.sh once for persistent TCC)"
if [[ "$SIGN_IDENTITY" != "-" ]]; then
  SIGN_LABEL="certificate '${SIGN_IDENTITY}' (persistent TCC)"
fi
echo "Built $APP_DIR (binary: $BIN_SIZE, bundle: $APP_SIZE, id: $BUNDLE_ID, sign: $SIGN_LABEL)"
