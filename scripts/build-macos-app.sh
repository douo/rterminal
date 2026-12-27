#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="${APP_NAME:-Agent Terminal}"
APP_BUNDLE_NAME="${APP_NAME}.app"
EXPECTED_APP_ID="local.agent-terminal"
EXPECTED_CODESIGN_IDENTITY="074B6E7241401A25C5E71A32F951B7BEE07A9CAC"

if [[ -n "${APP_ID:-}" && "$APP_ID" != "$EXPECTED_APP_ID" ]]; then
    echo "refusing to change formal bundle id: expected $EXPECTED_APP_ID, got $APP_ID" >&2
    exit 1
fi
APP_ID="$EXPECTED_APP_ID"

# 正式版固定使用同一个本地证书。TCC 按 bundle id + designated requirement 识别应用；
# 如果误用 ad-hoc 或另一张证书，重建后的应用会被当成新身份并再次索要辅助功能权限。
# 允许调用方显式传入 identity 只是为了兼容既有命令，但值必须与正式 identity 一致。
if [[ -n "${CODESIGN_IDENTITY:-}" && "$CODESIGN_IDENTITY" != "$EXPECTED_CODESIGN_IDENTITY" ]]; then
    echo "refusing inconsistent codesign identity: expected $EXPECTED_CODESIGN_IDENTITY, got $CODESIGN_IDENTITY" >&2
    exit 1
fi
CODESIGN_IDENTITY="$EXPECTED_CODESIGN_IDENTITY"

AVAILABLE_CODESIGN_IDENTITIES="$(security find-identity -v -p codesigning 2>/dev/null || true)"
if [[ "$AVAILABLE_CODESIGN_IDENTITIES" != *"$CODESIGN_IDENTITY"* ]]; then
    echo "required codesign identity is unavailable: $CODESIGN_IDENTITY" >&2
    exit 1
fi

if [[ -z "${CI:-}" && -f "$ROOT_DIR/.env.local" ]]; then
    # shellcheck source=/dev/null
    source "$ROOT_DIR/.env.local"
fi

PROFILE="${PROFILE:-release}"
TARGET_DIR="${TARGET_DIR:-${CARGO_TARGET_DIR:-$ROOT_DIR/target}}"
DIST_DIR="${DIST_DIR:-$ROOT_DIR/dist}"
export CARGO_TARGET_DIR="$TARGET_DIR"
APP_DIR="$DIST_DIR/$APP_BUNDLE_NAME"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
BIN_NAME="agent_terminal"
BIN_PATH="$TARGET_DIR/$PROFILE/$BIN_NAME"
WRAPPER_NAME="$BIN_NAME"
REAL_BIN_NAME="${BIN_NAME}-bin"
VERSION="$(
    awk -F ' = ' '
        $1 == "version" {
            gsub(/"/, "", $2);
            print $2;
            exit
        }
    ' "$ROOT_DIR/Cargo.toml"
)"

if [[ -z "$VERSION" ]]; then
    echo "failed to read version from Cargo.toml" >&2
    exit 1
fi

echo "Building $BIN_NAME ($PROFILE)..."
if [[ "$PROFILE" == "release" ]]; then
    cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --release
else
    cargo build --manifest-path "$ROOT_DIR/Cargo.toml" --profile "$PROFILE"
fi

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BIN_PATH" "$MACOS_DIR/$BIN_NAME"
mv "$MACOS_DIR/$BIN_NAME" "$MACOS_DIR/$REAL_BIN_NAME"

cat > "$MACOS_DIR/$WRAPPER_NAME" <<'WRAPPER'
#!/bin/sh
set -eu

TERM=xterm-256color
COLORTERM=truecolor
# 与 src/pty.rs 保持一致（ENG-11）：pty.rs 对每个 shell 都会设 TERM_PROGRAM=rterminal，
# 这里若写别的名字，下游工具的探测结果就会随启动方式变化。
TERM_PROGRAM=rterminal
: "${LANG:=en_US.UTF-8}"
: "${LC_CTYPE:=en_US.UTF-8}"

export TERM
export COLORTERM
export TERM_PROGRAM
export LANG
export LC_CTYPE

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname "$0")" && pwd)"
exec "$SCRIPT_DIR/agent_terminal-bin" "$@"
WRAPPER

chmod +x "$MACOS_DIR/$WRAPPER_NAME" "$MACOS_DIR/$REAL_BIN_NAME"

cat > "$CONTENTS_DIR/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>${WRAPPER_NAME}</string>
  <key>CFBundleIdentifier</key>
  <string>${APP_ID}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>${APP_NAME}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

echo "Codesigning with identity: $CODESIGN_IDENTITY"
codesign --force --deep --sign "$CODESIGN_IDENTITY" --identifier "$APP_ID" "$APP_DIR"

echo "Built app bundle:"
echo "  $APP_DIR"
