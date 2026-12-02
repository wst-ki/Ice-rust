#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_NAME="IceRust"
APP_VERSION="0.1.0"
BUNDLE_ID="${ICE_RUST_BUNDLE_ID:-dev.wstki.IceRust}"
PROFILE="release"
DO_INSTALL=false
DO_DMG=false

for arg in "$@"; do
  case "$arg" in
    release|debug) PROFILE="$arg" ;;
    --install) DO_INSTALL=true ;;
    --dmg) DO_DMG=true ;;
    -h|--help)
      echo "Usage: $0 [release|debug] [--install] [--dmg]"
      echo "  --install  Install signed ${APP_NAME}.app to /Applications/${APP_NAME}.app"
      echo "  --dmg      Build distributable target/bundle/${APP_NAME}-${APP_VERSION}-arm64.dmg"
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

if [[ -n "${ICE_RUST_SIGN_IDENTITY:-}" ]]; then
  SIGN_IDENTITY="$ICE_RUST_SIGN_IDENTITY"
elif security find-identity -v -p codesigning 2>/dev/null | grep -q '"IceRust Dev"'; then
  SIGN_IDENTITY="IceRust Dev"
else
  SIGN_IDENTITY="-"
fi

cd "$ROOT"

# Ensure AppIcon.icns exists (auto-generate from upstream Ice icon + bold Rust "R" if missing)
ICON_ICNS="$ROOT/assets/AppIcon.icns"
if [[ ! -f "$ICON_ICNS" ]]; then
  BASE_ICON="$ROOT/Ice/Assets.xcassets/AppIcon.appiconset/icon_512x512@2x.png"
  if [[ -f "$BASE_ICON" && -x "$ROOT/scripts/make-icon.swift" ]]; then
    TMP_ICONSET="$ROOT/target/icon_tmp/AppIcon.iconset"
    mkdir -p "$ROOT/assets" "$ROOT/target/icon_tmp"
    swift "$ROOT/scripts/make-icon.swift" "$BASE_ICON" "$TMP_ICONSET"
    iconutil -c icns "$TMP_ICONSET" -o "$ICON_ICNS"
    rm -rf "$ROOT/target/icon_tmp"
  fi
fi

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
RES_DIR="$CONTENTS/Resources"

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RES_DIR"

cp "$BIN_PATH" "$MACOS_DIR/$APP_NAME"
chmod +x "$MACOS_DIR/$APP_NAME"

ICON_PLIST_ENTRY=""
if [[ -f "$ICON_ICNS" ]]; then
  cp "$ICON_ICNS" "$RES_DIR/AppIcon.icns"
  ICON_PLIST_ENTRY=$'    <key>CFBundleIconFile</key>\n    <string>AppIcon</string>'
fi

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
${ICON_PLIST_ENTRY}
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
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

if [[ "$DO_INSTALL" == "true" ]]; then
  DEST_APP="/Applications/${APP_NAME}.app"
  pkill -x "$APP_NAME" 2>/dev/null || true
  sleep 0.3
  rm -rf "$DEST_APP"
  ditto "$APP_DIR" "$DEST_APP"
  touch "$DEST_APP"
  # If user enabled LaunchAgent earlier, repoint it cleanly to /Applications/IceRust.app.
  AGENT_PLIST="$HOME/Library/LaunchAgents/${BUNDLE_ID}.plist"
  if [[ -f "$AGENT_PLIST" ]]; then
    /usr/libexec/PlistBuddy -c "Set :Label ${BUNDLE_ID}" "$AGENT_PLIST" >/dev/null 2>&1 || true
    /usr/libexec/PlistBuddy -c "Set :ProgramArguments:0 ${DEST_APP}/Contents/MacOS/${APP_NAME}" "$AGENT_PLIST" >/dev/null 2>&1 || true
  fi
  echo "Installed to $DEST_APP"
fi

if [[ "$DO_DMG" == "true" ]]; then
  ARCH="$(uname -m)"
  DMG_PATH="$ROOT/target/bundle/${APP_NAME}-${APP_VERSION}-${ARCH}.dmg"
  DMG_STAGE="$ROOT/target/dmg_stage"
  rm -rf "$DMG_STAGE" "$DMG_PATH"
  mkdir -p "$DMG_STAGE"
  ditto "$APP_DIR" "$DMG_STAGE/${APP_NAME}.app"
  ln -s /Applications "$DMG_STAGE/Applications"
  hdiutil create -volname "$APP_NAME" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_PATH" >/dev/null
  rm -rf "$DMG_STAGE"
  DMG_SIZE="$(du -sh "$DMG_PATH" | awk '{print $1}')"
  echo "Packaged DMG: $DMG_PATH ($DMG_SIZE)"
fi
